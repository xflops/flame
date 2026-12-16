/*
Copyright 2023 The Flame Authors.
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

use std::error::Error;

use flame_rs as flame;
use flame_rs::apis::FlameContext;
use flame_rs::client::{ResourceRequirement, SessionAttributes};

pub async fn run(
    ctx: &FlameContext,
    app: &str,
    priority: &u32,
    resreq_str: &Option<String>,
    recoverable: bool,
) -> Result<(), Box<dyn Error>> {
    let current_ctx = ctx.get_current_context()?;
    let conn = flame::client::connect_with_tls(
        &current_ctx.cluster.endpoint,
        current_ctx.cluster.tls.as_ref(),
    )
    .await?;

    // `resreq` is optional now — when omitted, the server applies
    // `cluster.resreq` or a hardcoded fallback.
    let resreq = resreq_str
        .as_ref()
        .map(|s| ResourceRequirement::parse(s.as_str()))
        .transpose()?;

    let attr = SessionAttributes {
        recoverable,
        volumes: Default::default(),
        batch_size: 1,
        id: format!("{app}-{}", stdng::rand::short_name()),
        application: app.to_owned(),
        common_data: None,
        tokens: Default::default(),
        min_instances: 0,
        max_instances: None,
        priority: *priority,
        resreq,
    };

    let ssn = conn.create_session(&attr).await?;

    println!("Session <{}> was created.", ssn.id);

    Ok(())
}
