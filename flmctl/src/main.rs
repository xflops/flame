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
use std::io;

use clap::{CommandFactory, Parser, Subcommand};
use clap_complete::{generate, Shell};
use flame_rs::apis::FlameContext;

mod close;
mod create;
mod delete;
mod deploy;
mod helper;
mod list;
mod register;
mod resume;
mod suspend;
mod unregister;
mod update;
mod utils;
mod view;
mod volume;

#[derive(Parser)]
#[command(name = "flmctl")]
#[command(author = "XFLOPS <support@xflops.io>")]
#[command(version)]
#[command(about = "Flame command line", long_about = None)]
pub struct Cli {
    /// The configuration of flmctl
    #[arg(long)]
    config: Option<String>,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// View the object of Flame
    View {
        /// The name of a volume
        #[arg(short = 'v', long, value_parser = volume::name, conflicts_with_all = ["application", "session", "task", "node"])]
        volume: Option<String>,
        /// The name of application
        #[arg(short, long)]
        application: Option<String>,

        /// The id of session
        #[arg(short, long)]
        session: Option<String>,

        /// The id of task
        #[arg(short, long)]
        task: Option<String>,

        /// The name of node
        #[arg(short, long)]
        node: Option<String>,

        /// The output format of the view
        #[arg(short, long, value_parser = ["table", "json"])]
        output_format: Option<String>,
    },
    /// Update the object of Flame
    Update {
        /// The yaml file of the application
        #[arg(short, long)]
        application: Option<String>,
    },
    /// List the objects of Flame
    List(list::ListOptions),
    /// Close sessions in Flame
    Close {
        /// Comma-separated session ids
        #[arg(short, long, required = true, num_args = 1.., value_delimiter = ',')]
        session: Vec<String>,
    },
    /// Suspend an open session: running tasks finish, executors unbind, then the session is suspended
    Suspend {
        /// The id of the session
        session: String,
    },
    /// Resume a suspended session or reset exhausted binding retries on an open session
    Resume {
        /// The id of the session
        session: String,
    },
    /// Delete closed sessions, inactive nodes, or named volumes in Flame
    Delete {
        /// Explicit volume names to delete (deletion is asynchronous)
        #[arg(short = 'v', long, num_args = 1.., value_delimiter = ',', value_parser = volume::name, conflicts_with_all = ["session", "node", "limit", "number"])]
        volume: Option<Vec<String>>,
        /// Comma-separated session ids; with no value, Closed sessions on the selected page
        #[arg(short, long, num_args = 0.., value_delimiter = ',', required_unless_present_any = ["node", "volume"], conflicts_with_all = ["node", "volume"])]
        session: Option<Vec<String>>,
        /// Comma-separated node names; with no value, NotReady nodes on the selected page
        #[arg(short, long, num_args = 0.., value_delimiter = ',')]
        node: Option<Vec<String>>,
        /// Maximum number of entries in the page to inspect (zero selects 100).
        #[arg(long, default_value_t = 0)]
        limit: i32,
        /// One-based page to inspect (zero selects the first page).
        #[arg(long, default_value_t = 0)]
        number: i64,
    },
    /// Create a session or volume in Flame
    Create {
        /// Name for a new volume
        #[arg(short = 'v', long, value_parser = volume::name, conflicts_with_all = ["app", "recoverable", "priority", "resreq"])]
        volume: Option<String>,
        /// CSI driver alias (default: first configured HashMap entry; no ordering guarantee)
        #[arg(long, requires = "volume", conflicts_with = "app", value_parser = volume::name)]
        driver: Option<String>,
        /// Requested volume capacity, e.g. 1GiB
        #[arg(long, requires = "volume", conflicts_with = "app", value_parser = volume::capacity)]
        capacity: Option<u64>,
        /// Persist this session across session-manager restarts.
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        recoverable: bool,
        /// The name of Application
        #[arg(
            short,
            long,
            required_unless_present = "volume",
            conflicts_with = "volume"
        )]
        app: Option<String>,
        /// Session priority (higher = more important, default: 0)
        #[arg(short = 'p', long, default_value = "0")]
        priority: u32,
        /// Explicit resource request (format: "cpu=N,mem=SIZE,gpu=N").
        /// If omitted, server applies `cluster.resreq` from
        /// flame-cluster.yaml (or a hardcoded fallback when that is unset).
        #[arg(short, long)]
        resreq: Option<String>,
    },
    /// Register an application
    Register {
        /// The yaml file of the application
        #[arg(short, long)]
        file: String,
    },
    /// Deploy an application package to object cache and register it
    Deploy(Box<deploy::Options>),
    /// Unregister the application from Flame
    Unregister {
        /// The name of the application
        #[arg(short, long)]
        application: String,
    },
    /// Generate shell completion scripts
    Completion {
        /// Shell to generate completions for
        #[arg(value_enum)]
        shell: Shell,
    },
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    flame_rs::apis::init_logger()?;

    let cli = Cli::parse();
    let ctx = FlameContext::from_file(cli.config)?;

    match &cli.command {
        Some(Commands::List(options)) => list::run(&ctx, options).await?,
        Some(Commands::Close { session }) => close::run(&ctx, session).await?,
        Some(Commands::Delete {
            volume,
            session,
            node,
            limit,
            number,
        }) => {
            if let Some(names) = volume {
                volume::delete(&ctx, names).await?;
            } else {
                delete::run(
                    &ctx,
                    session.as_deref(),
                    node.as_deref(),
                    flame_rs::client::Paging {
                        limit: *limit,
                        number: *number,
                        total: None,
                    },
                )
                .await?
            }
        }
        Some(Commands::Suspend { session }) => suspend::run(&ctx, session).await?,
        Some(Commands::Resume { session }) => resume::run(&ctx, session).await?,
        Some(Commands::Create {
            volume,
            driver,
            capacity,
            recoverable,
            app,
            priority,
            resreq,
        }) => {
            if let Some(name) = volume {
                volume::create(&ctx, name, driver.as_deref(), *capacity).await?;
            } else {
                create::run(
                    &ctx,
                    app.as_deref().ok_or("application is required")?,
                    priority,
                    resreq,
                    *recoverable,
                )
                .await?;
            }
        }
        Some(Commands::View {
            volume,
            application,
            session,
            task,
            node,
            output_format,
        }) => {
            if let Some(name) = volume {
                volume::view(&ctx, name, output_format.as_deref()).await?;
            } else {
                view::run(&ctx, output_format, application, session, task, node).await?;
            }
        }
        Some(Commands::Register { file }) => register::run(&ctx, file).await?,
        Some(Commands::Deploy(options)) => deploy::run(&ctx, options).await?,
        Some(Commands::Unregister { application }) => unregister::run(&ctx, application).await?,
        Some(Commands::Update { application }) => update::run(&ctx, application).await?,
        Some(Commands::Completion { shell }) => {
            generate(*shell, &mut Cli::command(), "flmctl", &mut io::stdout());
        }
        _ => helper::run().await?,
    };

    Ok(())
}

#[cfg(test)]
mod tests;
