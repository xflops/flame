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

//! Named volume CLI operations. Provisioning and deletion complete asynchronously.

use std::error::Error;

use comfy_table::{presets::NOTHING, Table};
use flame_rs::apis::FlameContext;
use flame_rs::client::{self, Connection};
use flame_rs::volume::{Volume, VolumeAttributes};

pub(crate) fn name(value: &str) -> Result<String, String> {
    common::apis::validate_volume_name(value).map_err(|error| error.to_string())?;
    Ok(value.to_string())
}

pub(crate) fn capacity(value: &str) -> Result<u64, String> {
    let bytes = common::ctx::parse_memory_size(value).map_err(|error| error.to_string())?;
    if bytes == 0 || bytes > i64::MAX as u64 {
        return Err("capacity must be positive and fit the CSI signed byte range".into());
    }
    Ok(bytes)
}

async fn connect(ctx: &FlameContext) -> Result<Connection, Box<dyn Error>> {
    let current = ctx.get_current_context()?;
    Ok(client::connect_with_tls(&current.cluster.endpoint, current.cluster.tls.as_ref()).await?)
}

pub(crate) fn attributes(
    name: &str,
    driver: Option<&str>,
    capacity_bytes: Option<u64>,
) -> VolumeAttributes {
    VolumeAttributes {
        name: name.into(),
        driver: driver.unwrap_or_default().into(),
        capacity_bytes,
        ..Default::default()
    }
}

pub(crate) async fn create(
    ctx: &FlameContext,
    name: &str,
    driver: Option<&str>,
    capacity_bytes: Option<u64>,
) -> Result<(), Box<dyn Error>> {
    let volume = connect(ctx)
        .await?
        .create_volume(&attributes(name, driver, capacity_bytes))
        .await?;
    println!(
        "Volume <{}> provisioning accepted (id: {}, state: {:?}).",
        volume.attributes.name, volume.id, volume.state
    );
    Ok(())
}

pub(crate) async fn delete(ctx: &FlameContext, names: &[String]) -> Result<(), Box<dyn Error>> {
    let conn = connect(ctx).await?;
    let mut failed = 0;
    for name in names {
        match conn.delete_volume(name).await {
            Ok(()) => println!("Volume <{name}> deletion requested."),
            Err(error) => {
                failed += 1;
                eprintln!("Failed to delete volume <{name}>: {error}");
            }
        }
    }
    if failed > 0 {
        return Err(format!("failed to delete {failed} volume(s)").into());
    }
    Ok(())
}

pub(crate) fn format(volume: &Volume) -> String {
    let mut table = Table::new();
    table.load_style(NOTHING);
    let capacity = |bytes: Option<u64>| {
        bytes
            .map(crate::utils::format_memory)
            .unwrap_or_else(|| "unspecified".into())
    };
    for (field, value) in [
        ("Volume:", volume.attributes.name.clone()),
        ("ID:", volume.id.clone()),
        ("State:", format!("{:?}", volume.state)),
        ("Driver:", volume.attributes.driver.clone()),
        (
            "Requested capacity:",
            capacity(volume.attributes.capacity_bytes),
        ),
        ("Provisioned capacity:", capacity(volume.capacity_bytes)),
        ("Read only:", volume.attributes.read_only.to_string()),
        (
            "Experimental options:",
            format!("{:#?}", volume.attributes.parameters),
        ),
        (
            "Backend driver:",
            volume.driver_name.clone().unwrap_or_default(),
        ),
        (
            "Backend handle:",
            volume.volume_handle.clone().unwrap_or_default(),
        ),
    ] {
        table.add_row([field.to_string(), value]);
    }
    format!(
        "{table}\nEvents:\n{}",
        crate::view::format_events(&volume.events)
    )
}

pub(crate) async fn view(
    ctx: &FlameContext,
    name: &str,
    output: Option<&str>,
) -> Result<(), Box<dyn Error>> {
    let volume = connect(ctx).await?.get_volume(name).await?;
    if output == Some("json") {
        println!("{}", serde_json::to_string_pretty(&volume)?);
    } else {
        print!("{}", format(&volume));
    }
    Ok(())
}
