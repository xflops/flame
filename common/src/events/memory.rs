/*
Copyright 2025 The Flame Authors.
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

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use stdng::{lock_ptr, new_ptr, MutexPtr};

use crate::apis::{Event, EventScope, ALL_EVENT_SUBJECTS};
use crate::FlameError;

use super::EventManager;

#[derive(Clone, Debug)]
struct InMemoryEvent {
    subject: i64,
    code: i32,
    message: String,
    creation_time: i64,
}

pub struct MemoryEventManager {
    events: MutexPtr<HashMap<EventScope, Vec<InMemoryEvent>>>,
}

impl MemoryEventManager {
    pub fn new() -> Self {
        Self {
            events: new_ptr(HashMap::new()),
        }
    }
}

impl Default for MemoryEventManager {
    fn default() -> Self {
        Self::new()
    }
}

impl EventManager for MemoryEventManager {
    fn setup_events(&self, scope: EventScope) -> Result<(), FlameError> {
        lock_ptr!(self.events)?.entry(scope.root()).or_default();
        Ok(())
    }

    fn record_event(&self, scope: EventScope, event: Event) -> Result<(), FlameError> {
        let mut events = lock_ptr!(self.events)?;
        let resource_scope = scope.root();
        let history = events
            .get_mut(&resource_scope)
            .ok_or_else(|| FlameError::NotFound("Event storage not found".into()))?;
        history.push(InMemoryEvent {
            subject: scope.subject,
            code: event.code,
            message: event.message.unwrap_or_default(),
            creation_time: event.creation_time.timestamp_millis(),
        });
        Ok(())
    }

    fn find_events(&self, scope: EventScope) -> Result<Vec<Event>, FlameError> {
        let events = lock_ptr!(self.events)?;
        let Some(history) = events.get(&scope.root()) else {
            return Ok(vec![]);
        };
        let mut event_list = Vec::new();
        for e in history
            .iter()
            .filter(|event| scope.subject == ALL_EVENT_SUBJECTS || event.subject == scope.subject)
        {
            let creation_time = DateTime::<Utc>::from_timestamp_millis(e.creation_time)
                .ok_or(FlameError::Internal("Invalid creation time".to_string()))?;
            event_list.push(Event {
                code: e.code,
                message: Some(e.message.clone()),
                creation_time,
            });
        }
        Ok(event_list)
    }

    fn remove_events(&self, scope: EventScope) -> Result<(), FlameError> {
        let mut events = lock_ptr!(self.events)?;
        events.remove(&scope.root());
        Ok(())
    }

    fn clear(&self) -> Result<(), FlameError> {
        let mut events = lock_ptr!(self.events)?;
        for history in events.values_mut() {
            history.clear();
        }
        Ok(())
    }
}
