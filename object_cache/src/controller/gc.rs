/*
Copyright 2026 The Flame Authors.
Licensed under the Apache License, Version 2.0 (the "License");
you may not use this file except in compliance with the License.
You may obtain a copy of the License at

    http://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software
distributed under the License is distributed on an "AS IS" BASIS,
WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
See the License for the specific language governing permissions and
limitations under the License.
*/

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use common::apis::{Volume, VolumeState};
use common::{FlameError, PACKAGE_SESSION, SHARED_SESSION};
use rpc::flame::v1::{
    self as flame_rpc, ListApplicationsRequest, ListSessionsRequest, ListVolumesRequest, Paging,
};
use tokio::time::{interval, MissedTickBehavior};

use super::Controller;
use crate::metadata::Metadata;
use crate::model::{ObjectFilter, ObjectKey, ObjectMetadata};
use crate::volumes::VolumeCache;

const VOLUME_GC_BATCH_SIZE: usize = 1000;
const STALE_GRACE_MILLIS: i64 = 10_000;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ApplicationState {
    Enabled,
    Disabled,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct ApplicationSnapshot {
    pub(super) state: ApplicationState,
    pub(super) creation_time: i64,
}
type ApplicationMap = HashMap<String, ApplicationSnapshot>;
type SessionMap = HashMap<String, String>;
#[derive(Clone, Default)]
pub(super) struct LivenessSnapshot {
    pub(super) applications: ApplicationMap,
    pub(super) sessions: SessionMap,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum StaleReason {
    MissingSession,
    PreviousApplication,
    MissingApplication,
}
#[derive(Default)]
pub(super) struct ReconcileStats {
    pub(super) candidates: usize,
    pub(super) deleted: usize,
    pub(super) failures: usize,
}

/// Exact owner filters make absence independent of global list size and ordering.
pub(super) async fn snapshot(
    metadata: &dyn Metadata,
    key: &ObjectKey,
) -> Result<LivenessSnapshot, FlameError> {
    let paging = Some(Paging {
        limit: 1,
        number: 1,
        total: None,
    });
    let mut snapshot = LivenessSnapshot::default();
    if matches!(key.session_id.as_str(), PACKAGE_SESSION | SHARED_SESSION) {
        let response = metadata
            .list_applications(ListApplicationsRequest {
                names: vec![key.app_name.clone()],
                state: None,
                paging,
            })
            .await
            .map_err(FlameError::from)?;
        snapshot.applications = validate_applications(response.applications)?;
        validate_owner_page(
            response.paging.as_ref(),
            &key.app_name,
            snapshot.applications.keys().map(String::as_str),
        )?;
    } else {
        let response = metadata
            .list_sessions(ListSessionsRequest {
                ids: vec![key.session_id.clone()],
                application: None,
                state: None,
                paging,
            })
            .await
            .map_err(FlameError::from)?;
        snapshot.sessions = validate_sessions(response.sessions)?;
        validate_owner_page(
            response.paging.as_ref(),
            &key.session_id,
            snapshot.sessions.keys().map(String::as_str),
        )?;
    }
    Ok(snapshot)
}

#[async_trait]
pub(crate) trait GarbageCollectableStorage: Send + Sync {
    /// List the filesystem object metadata eligible for garbage-collection classification.
    async fn list(&self, filter: &ObjectFilter) -> Result<Vec<ObjectMetadata>, FlameError>;
    /// Delete one exact stale object without waiting for readers or accepted writes.
    async fn delete(&self, metadata: &ObjectMetadata) -> Result<bool, FlameError>;
}
#[async_trait]
impl GarbageCollectableStorage for Controller {
    /// List the filesystem object metadata through the controller's storage adapter.
    async fn list(&self, filter: &ObjectFilter) -> Result<Vec<ObjectMetadata>, FlameError> {
        Controller::list(self, filter).await
    }
    /// Remove stale session data internally without exposing a public delete RPC.
    async fn delete(&self, metadata: &ObjectMetadata) -> Result<bool, FlameError> {
        Controller::delete_if_unchanged(self, metadata).await
    }
}

pub(crate) struct GarbageCollector {
    storage: Arc<dyn GarbageCollectableStorage>,
    metadata: Arc<dyn Metadata>,
    interval: Duration,
}
impl GarbageCollector {
    /// Configure session-aware filesystem cleanup without requiring FSM availability during startup.
    pub(super) fn new(
        storage: Arc<Controller>,
        metadata: Arc<dyn Metadata>,
        interval: Duration,
    ) -> Self {
        Self {
            storage,
            metadata,
            interval,
        }
    }
    /// Reconcile periodically and keep later cycles available after transient listing or deletion failures.
    pub(crate) async fn run(self, volumes: Arc<VolumeCache>) {
        let mut ticker = interval(self.interval);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            let started = std::time::Instant::now();
            let (objects, mounts) =
                tokio::join!(self.object_gc(now_millis()), self.volume_gc(&volumes));
            if let Err(error) = mounts {
                tracing::warn!(%error, "cache volume cleanup failed; retrying next GC pass");
            }
            match objects {
                Ok(stats) => tracing::info!(
                    candidates = stats.candidates,
                    deleted = stats.deleted,
                    failures = stats.failures,
                    elapsed_ms = started.elapsed().as_millis(),
                    "object storage garbage collection completed"
                ),
                Err(error) => {
                    tracing::warn!(error = %error, elapsed_ms = started.elapsed().as_millis(), "object storage garbage collection skipped")
                }
            }
        }
    }
    /// Recheck each exact owner before conditionally deleting its observed object.
    pub(super) async fn object_gc(&self, now: i64) -> Result<ReconcileStats, FlameError> {
        let objects = self.storage.list(&ObjectFilter::AllObject).await?;
        let mut stats = ReconcileStats::default();
        for metadata in objects {
            let key = match ObjectKey::try_from(metadata.key.as_str()) {
                Ok(key) => key,
                Err(error) => {
                    tracing::warn!(key = %metadata.key, %error, "ignoring invalid object key during garbage collection");
                    continue;
                }
            };
            let result = async {
                let observed = snapshot(self.metadata.as_ref(), &key).await?;
                if classify_stale(&observed, &key, metadata.creation_time, now).is_none() {
                    return Ok(false);
                }
                stats.candidates += 1;
                let current = snapshot(self.metadata.as_ref(), &key).await?;
                if classify_stale(&current, &key, metadata.creation_time, now).is_none() {
                    return Ok(false);
                }
                self.storage.delete(&metadata).await
            }
            .await;
            match result {
                Ok(true) => {
                    stats.deleted += 1;
                    tracing::debug!(key = %metadata.key, "deleted stale object");
                }
                Ok(false) => {}
                Err(error) => {
                    stats.failures += 1;
                    tracing::warn!(key = %metadata.key, %error, "deferred object garbage collection");
                }
            }
        }
        Ok(stats)
    }
    /// GC owns liveness classification; the manager only executes conditional unpublish.
    pub(crate) async fn volume_gc(&self, volumes: &VolumeCache) -> Result<(), FlameError> {
        let publications = volumes.publications().await;
        let mut error = None;
        let mut names = BTreeSet::new();
        for (id, publication) in &publications {
            if let Some(held) = publication.as_ref() {
                names.insert(held.volume.name().to_owned());
            } else if let Err(failure) = volumes.unpublish(id, publication).await {
                // Pending cleanup never depends on a successful frontend lookup.
                error = Some(failure);
            }
        }

        let names: Vec<_> = names.into_iter().collect();
        let mut current = HashMap::new();
        for batch in names.chunks(VOLUME_GC_BATCH_SIZE) {
            // Each name matches at most one record, so the entire filtered set
            // fits on the first page. Never infer absence from a partial page.
            let limit = batch.len() as i32;
            let response = self
                .metadata
                .list_volumes(ListVolumesRequest {
                    names: batch.to_vec(),
                    paging: Some(Paging {
                        limit,
                        number: 1,
                        total: None,
                    }),
                })
                .await
                .map_err(FlameError::from)?;
            let paging = response
                .paging
                .ok_or_else(|| invalid("volume listing missing paging"))?;
            if paging.limit != limit
                || paging.number != 1
                || paging.total != Some(response.volumes.len() as u64)
                || response.volumes.len() > batch.len()
            {
                return Err(invalid(
                    "volume listing is incomplete or has inconsistent paging",
                ));
            }
            for record in response.volumes {
                let volume = Volume::try_from(record)?;
                uuid::Uuid::parse_str(&volume.id)
                    .map_err(|_| invalid("volume listing returned an invalid identity"))?;
                if !batch.iter().any(|name| name == volume.name())
                    || current.insert(volume.name().to_owned(), volume).is_some()
                {
                    return Err(invalid(
                        "volume listing returned an unexpected or duplicate name",
                    ));
                }
            }
        }

        // Do not change healthy publications until every batch is complete.
        for (id, publication) in publications {
            let Some(held) = publication.as_ref() else {
                continue;
            };
            if current
                .get(held.volume.name())
                .is_some_and(|volume| volume.id == id && volume.state != VolumeState::Deleting)
            {
                continue;
            }
            if let Err(failure) = volumes.unpublish(&id, &publication).await {
                error = Some(failure);
            }
        }
        match error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    #[cfg(test)]
    /// Inject validated liveness snapshots and observable storage for deterministic collection tests.
    pub(crate) fn with_dependencies(
        storage: Arc<dyn GarbageCollectableStorage>,
        metadata: Arc<dyn Metadata>,
    ) -> Self {
        Self {
            storage,
            metadata,
            interval: Duration::from_secs(60),
        }
    }
}

/// Reject malformed application records before they can authorize application-owned object deletion.
pub(super) fn validate_applications(
    applications: Vec<flame_rpc::Application>,
) -> Result<ApplicationMap, FlameError> {
    let mut result = HashMap::with_capacity(applications.len());
    for application in applications {
        let metadata = application
            .metadata
            .ok_or_else(|| invalid("ListApplications returned an application without metadata"))?;
        let key = ObjectKey::from_path(&format!("{}/{PACKAGE_SESSION}", metadata.name))
            .map_err(|_| invalid("ListApplications returned an invalid application name"))?;
        if key.app_name != metadata.name
            || key.session_id != PACKAGE_SESSION
            || key.object_id.is_some()
        {
            return Err(invalid(
                "ListApplications returned an invalid application name",
            ));
        }
        let status = application
            .status
            .ok_or_else(|| invalid("ListApplications returned an application without status"))?;
        if status.creation_time <= 0 {
            return Err(invalid(
                "ListApplications returned an invalid creation time",
            ));
        }
        let state = match flame_rpc::ApplicationState::try_from(status.state)
            .map_err(|_| invalid("ListApplications returned an unknown state"))?
        {
            flame_rpc::ApplicationState::Enabled => ApplicationState::Enabled,
            flame_rpc::ApplicationState::Disabled => ApplicationState::Disabled,
        };
        if result
            .insert(
                metadata.name,
                ApplicationSnapshot {
                    state,
                    creation_time: status.creation_time,
                },
            )
            .is_some()
        {
            return Err(invalid("ListApplications returned a duplicate application"));
        }
    }
    Ok(result)
}

/// Validate every session identity and application owner while retaining open, closed, and suspended sessions alike.
pub(super) fn validate_sessions(
    sessions: Vec<flame_rpc::Session>,
) -> Result<SessionMap, FlameError> {
    let mut result = HashMap::with_capacity(sessions.len());
    for session in sessions {
        let metadata = session
            .metadata
            .ok_or_else(|| invalid("ListSessions returned a session without metadata"))?;
        let spec = session
            .spec
            .ok_or_else(|| invalid("ListSessions returned a session without spec"))?;
        let status = session
            .status
            .ok_or_else(|| invalid("ListSessions returned a session without status"))?;
        let key = ObjectKey::from_path(&format!("{}/{}", spec.application, metadata.id))
            .map_err(|_| invalid("ListSessions returned an invalid session identity"))?;
        if key.app_name != spec.application
            || key.session_id != metadata.id
            || key.object_id.is_some()
            || key.is_all_sessions()
        {
            return Err(invalid("ListSessions returned an invalid session identity"));
        }
        flame_rpc::SessionState::try_from(status.state)
            .map_err(|_| invalid("ListSessions returned an unknown state"))?;
        if status.creation_time <= 0 {
            return Err(invalid("ListSessions returned an invalid creation time"));
        }
        if result.insert(metadata.id, spec.application).is_some() {
            return Err(invalid("ListSessions returned a duplicate session id"));
        }
    }
    Ok(result)
}

/// Classify session data by absence only; package and shared namespaces follow application ownership.
pub(super) fn classify_stale(
    snapshot: &LivenessSnapshot,
    key: &ObjectKey,
    creation_time: i64,
    now: i64,
) -> Option<StaleReason> {
    if matches!(key.session_id.as_str(), PACKAGE_SESSION | SHARED_SESSION) {
        return match snapshot.applications.get(&key.app_name) {
            Some(ApplicationSnapshot {
                state: ApplicationState::Enabled,
                creation_time: application_time,
            }) if creation_time.saturating_add(STALE_GRACE_MILLIS) < *application_time => {
                Some(StaleReason::PreviousApplication)
            }
            Some(_) => None,
            None if creation_time.saturating_add(STALE_GRACE_MILLIS) < now => {
                Some(StaleReason::MissingApplication)
            }
            None => None,
        };
    }
    if !snapshot
        .sessions
        .get(&key.session_id)
        .is_some_and(|application| application == &key.app_name)
        && creation_time.saturating_add(STALE_GRACE_MILLIS) < now
    {
        Some(StaleReason::MissingSession)
    } else {
        None
    }
}
/// Only an exact, complete identity/count pair can establish owner absence.
pub(super) fn validate_owner_page<'a>(
    paging: Option<&Paging>,
    expected: &str,
    identities: impl IntoIterator<Item = &'a str>,
) -> Result<(), FlameError> {
    let paging = paging.ok_or_else(|| invalid("owner lookup missing paging"))?;
    if paging.limit != 1 || paging.number != 1 {
        return Err(invalid("owner lookup has inconsistent paging"));
    }
    let identities = identities.into_iter().collect::<Vec<_>>();
    match (paging.total, identities.as_slice()) {
        (Some(0), []) => Ok(()),
        (Some(1), [identity]) if *identity == expected => Ok(()),
        _ => Err(invalid("owner lookup identity or count mismatch")),
    }
}

/// Describe an invalid liveness response without authorizing any deletion.
fn invalid(message: &str) -> FlameError {
    FlameError::InvalidState(message.into())
}
/// Return the current Unix timestamp in milliseconds for the creation grace period.
fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}
