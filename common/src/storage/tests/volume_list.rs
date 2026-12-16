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

use super::*;
use crate::apis::{Paging, Session, Volume, VolumeAttributes, VolumeFilter, VolumeMount};
use rpc::flame::v1 as rpc;

#[tokio::test]
async fn volume_lists_use_canonical_filters_ordered_pages_and_filtered_total() {
    let directory = tempfile::tempdir().unwrap();
    let mut context = FlameClusterContext::default();
    context.cluster.storage = format!("fs://{}", directory.path().display());
    let storage = new_ptr(&context).await.unwrap();
    for name in ["gamma", "alpha", "beta"] {
        storage
            .create_volume(&Volume::new(VolumeAttributes {
                name: name.into(),
                driver: "nfs".into(),
                parameters: HashMap::new(),
                capacity_bytes: None,
                read_only: false,
            }))
            .await
            .unwrap();
    }
    let filter = VolumeFilter::try_from(rpc::ListVolumesRequest {
        names: vec!["GAMMA".into(), "ALPHA".into(), "alpha".into()],
        paging: Some(rpc::Paging {
            limit: 1,
            number: 2,
            total: Some(999),
        }),
    })
    .unwrap();
    let page = storage.list_volumes(Some(&filter)).await.unwrap();
    assert_eq!(page.len(), 1);
    assert_eq!(page[0].name(), "gamma");
    assert_eq!(page.paging.total(), Some(2));

    let all = storage.list_volumes(None).await.unwrap();
    assert_eq!(
        all.iter().map(Volume::name).collect::<Vec<_>>(),
        vec!["alpha", "beta", "gamma"]
    );
    assert_eq!(all.paging.total(), Some(3));

    let mut session = Session {
        volumes: ["gamma", "alpha"]
            .into_iter()
            .map(|name| {
                (
                    name.into(),
                    VolumeMount {
                        mount_path: format!("/mnt/{name}"),
                        read_only: false,
                        source: None,
                    },
                )
            })
            .collect(),
        ..Default::default()
    };
    let filter = VolumeFilter::by_session(&session);
    assert!(filter.paging.is_none());
    let selected = storage.list_volumes(Some(&filter)).await.unwrap();
    assert_eq!(
        selected.iter().map(Volume::name).collect::<Vec<_>>(),
        vec!["alpha", "gamma"]
    );
    assert_eq!(selected.paging.total(), Some(2));

    session.volumes.clear();
    let filter = VolumeFilter::by_session(&session);
    assert_eq!(filter.names, Some(vec![]));
    let selected = storage.list_volumes(Some(&filter)).await.unwrap();
    assert!(selected.is_empty());
    assert_eq!(selected.paging.total(), Some(0));

    for names in [vec![], vec!["missing".into()]] {
        let page = storage
            .list_volumes(Some(&VolumeFilter {
                names: Some(names),
                paging: None,
            }))
            .await
            .unwrap();
        assert!(page.is_empty());
        assert_eq!(page.paging.total(), Some(0));
    }

    // Internal callers use the same case-insensitive name contract as RPC callers.
    let page = storage
        .list_volumes(Some(&VolumeFilter {
            names: Some(vec!["BETA".into()]),
            paging: None,
        }))
        .await
        .unwrap();
    assert_eq!(page.len(), 1);
    assert_eq!(page[0].name(), "beta");
    assert!(storage
        .list_volumes(Some(&VolumeFilter {
            names: Some(vec!["../invalid".into()]),
            paging: None,
        }))
        .await
        .is_err());
}

#[test]
fn volume_filter_converts_wire_defaults_and_rejects_invalid_names_or_paging() {
    let all = VolumeFilter::try_from(rpc::ListVolumesRequest::default()).unwrap();
    assert!(all.names.is_none());
    assert!(all.paging.is_some());
    let canonical = VolumeFilter::try_from(rpc::ListVolumesRequest {
        names: vec!["Data".into()],
        ..Default::default()
    })
    .unwrap();
    assert_eq!(canonical.names, Some(vec!["data".into()]));
    assert!(VolumeFilter::try_from(rpc::ListVolumesRequest {
        names: vec!["../invalid".into()],
        ..Default::default()
    })
    .is_err());
    assert!(VolumeFilter::try_from(rpc::ListVolumesRequest {
        paging: Some(rpc::Paging {
            limit: 1001,
            number: 1,
            total: None
        }),
        ..Default::default()
    })
    .is_err());
}

#[tokio::test]
async fn cache_and_engine_volume_pages_agree_for_both_storage_engines() {
    for file_backed in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let mut context = FlameClusterContext::default();
        context.cluster.storage = if file_backed {
            format!("fs://{}", directory.path().display())
        } else {
            crate::storage::tests::filesystem_url()
        };
        let storage = new_ptr(&context).await.unwrap();
        for name in ["Gamma", "Alpha", "Beta"] {
            let volume = storage
                .create_volume(&Volume::new(VolumeAttributes {
                    name: name.into(),
                    driver: "nfs".into(),
                    parameters: HashMap::new(),
                    capacity_bytes: None,
                    read_only: false,
                }))
                .await
                .unwrap();
            storage
                .record_event(
                    EventScope::from(&volume),
                    Event {
                        code: 1,
                        message: Some("created".into()),
                        creation_time: Utc::now(),
                    },
                )
                .await
                .unwrap();
        }
        let shared = storage.get_volume_ptr("ALPHA").await.unwrap();
        storage.load_data().await.unwrap();
        assert!(Arc::ptr_eq(
            &shared,
            &storage.get_volume_ptr("alpha").await.unwrap()
        ));
        let filters = [
            None,
            Some(VolumeFilter {
                names: Some(vec!["GAMMA".into(), "Alpha".into(), "alpha".into()]),
                paging: Some(Paging::new().with_limit(1).unwrap().with_number(2).unwrap()),
            }),
            Some(VolumeFilter {
                names: Some(vec![]),
                paging: None,
            }),
        ];
        for filter in filters {
            let page = storage.find_volumes(filter.as_ref()).await.unwrap();
            let metadata = storage.find_volume_metadata(filter.as_ref()).await.unwrap();
            assert_eq!(page.paging, metadata.paging);
            assert_eq!(page.len(), metadata.len());
            for (volume, metadata) in page.iter().zip(metadata.iter()) {
                assert_eq!(volume.id, metadata.id);
                assert_eq!(volume.events.len(), 1);
                assert!(metadata.events.is_empty());
            }
        }
        let invalid = VolumeFilter {
            names: Some(vec!["../invalid".into()]),
            paging: None,
        };
        assert!(storage.find_volumes(Some(&invalid)).await.is_err());
        assert!(storage.find_volume_metadata(Some(&invalid)).await.is_err());
    }
}
