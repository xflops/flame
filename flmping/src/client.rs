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

mod apis;

use std::error::Error;
use std::future::Future;
use std::io::{self, Write};
use std::time::Instant;

use byte_unit::Byte;
use clap::Parser;
use futures::future::try_join_all;
use futures::stream::FuturesUnordered;
use futures::StreamExt;
use indicatif::HumanCount;
use serde_derive::{Deserialize, Serialize};

use crate::apis::{PingRequest, PingResponse};

use flame::apis::FlameError;
use flame::client::{Session, SessionOptions, TaskResult};
use flame_rs::{self as flame};

#[derive(Parser)]
#[command(name = "flmping")]
#[command(author = "XFLOPS <support@xflops.io>")]
#[command(version)]
#[command(about = "Flame Ping", long_about = None)]
struct Cli {
    /// Persist sessions across session-manager restarts
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    recoverable: bool,
    /// The number of tasks to run
    #[arg(short, long, default_value = "10")]
    task_num: i32,
    #[arg(short, long)]
    /// The common data to pass to the tasks
    common_data: Option<String>,
    /// The duration (milliseconds) to sleep for the tasks
    #[arg(short, long)]
    duration: Option<u64>,
    /// The memory (bytes) to allocate to the tasks
    #[arg(short, long)]
    memory: Option<String>,
    /// Performance benchmark mode (summary only, no per-task output)
    #[arg(short, long, default_value = "false")]
    perf: bool,
    /// Session priority (higher value = higher priority, default: 0 = lowest)
    #[arg(short = 'P', long, default_value = "0")]
    priority: u32,
    /// Explicit resource request (format: "cpu=N,mem=SIZE,gpu=N").
    /// If omitted, server applies `cluster.resreq` (or a
    /// hardcoded fallback when that is unset).
    #[arg(short, long)]
    resreq: Option<String>,
}

const DEFAULT_APP: &str = "flmping";

#[derive(Debug, Clone, Serialize, Deserialize, flame::FlameMessage)]
struct PingCommonData {
    value: String,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    flame::apis::init_logger()?;
    let cli = Cli::parse();

    let task_num = cli.task_num;
    let memory = match cli.memory {
        Some(s) => Some(Byte::parse_str(&s, true)?.as_u64()),
        None => None,
    };

    let ssn_creation_start_time = Instant::now();
    let mut options = SessionOptions::new(DEFAULT_APP)
        .priority(cli.priority)
        .recoverable(cli.recoverable);
    if let Some(resreq) = cli.resreq.as_deref() {
        options = options.resreq(resreq);
    }
    if let Some(common_data) = cli.common_data {
        options = options.common_data(&PingCommonData { value: common_data })?;
    }
    let ssn = flame::create_session(options).await?;
    let ssn_creation_end_time = Instant::now();

    let ssn_creation_time = ssn_creation_end_time
        .duration_since(ssn_creation_start_time)
        .as_millis();
    println!("Session <{}> was created in <{ssn_creation_time} ms>, start to run <{}> tasks in the session:\n", ssn.id, HumanCount(task_num as u64));

    if cli.perf {
        run_perf_mode(&ssn, task_num, cli.duration, memory).await?;
    } else {
        run_output_mode(&ssn, task_num, cli.duration, memory).await?;
    }

    ssn.close().await?;

    Ok(())
}

async fn run_tasks(
    ssn: &Session,
    task_num: i32,
    duration: Option<u64>,
    memory: Option<u64>,
) -> Result<(u128, Vec<TaskResult<PingResponse>>), Box<dyn Error>> {
    let input = PingRequest { duration, memory };
    let start = Instant::now();

    let handles = try_join_all((0..task_num).map(|_| ssn.run::<_, PingResponse>(&input))).await?;
    let tasks = try_join_all(handles).await?;

    Ok((start.elapsed().as_millis(), tasks))
}

async fn run_perf_mode(
    ssn: &Session,
    task_num: i32,
    duration: Option<u64>,
    memory: Option<u64>,
) -> Result<(), Box<dyn Error>> {
    let (duration_ms, tasks) = run_tasks(ssn, task_num, duration, memory).await?;
    let succeeded = tasks.iter().filter(|task| task.is_succeed()).count() as u32;
    print_perf_summary(succeeded, task_num, duration_ms);

    Ok(())
}

async fn run_output_mode(
    ssn: &Session,
    task_num: i32,
    duration: Option<u64>,
    memory: Option<u64>,
) -> Result<(), Box<dyn Error>> {
    let input = PingRequest { duration, memory };
    let start = Instant::now();
    let tasks = (0..task_num).map(|_| async { ssn.run::<_, PingResponse>(&input).await?.await });
    print_outputs(tasks, &ssn.id, task_num, &mut io::stdout()).await?;
    let duration_ms = start.elapsed().as_millis();

    println!(
        "\n\n<{}> tasks was completed in <{} ms>.\n",
        HumanCount(task_num as u64),
        HumanCount(duration_ms as u64)
    );

    Ok(())
}

async fn print_outputs<F>(
    tasks: impl IntoIterator<Item = F>,
    session_id: &str,
    task_num: i32,
    writer: &mut impl Write,
) -> Result<(), Box<dyn Error>>
where
    F: Future<Output = Result<TaskResult<PingResponse>, FlameError>>,
{
    let session_width = session_id.len().max("Session".len());
    let task_width = task_num.max(0).to_string().len().max("Task".len());
    let state_width = "Cancelled".len();
    writeln!(
        writer,
        " {:<session_width$} {:<task_width$} {:<state_width$} Output",
        "Session", "Task", "State"
    )?;
    writer.flush()?;

    let mut pending: FuturesUnordered<_> = tasks.into_iter().collect();
    while let Some(task) = pending.next().await {
        let task = task?;
        let output = if task.is_succeed() {
            task.output.map(|output| output.message).unwrap_or_default()
        } else {
            format_task_error(&task)
        };
        writeln!(
            writer,
            " {:<session_width$} {:<task_width$} {:<state_width$} {}",
            task.session_id,
            task.task_id,
            task.state.to_string(),
            output
        )?;
        writer.flush()?;
    }
    Ok(())
}

fn format_task_error(task: &TaskResult<PingResponse>) -> String {
    match (task.error_code, task.error_message.as_deref()) {
        (Some(code), Some(message)) => format!("code <{}>: {}", code, message),
        (Some(code), None) => format!("code <{}>", code),
        (None, Some(message)) => message.to_string(),
        (None, None) => String::new(),
    }
}

fn print_perf_summary(succeeded: u32, task_num: i32, duration_ms: u128) {
    let duration_secs = duration_ms as f64 / 1000.0;
    let throughput = if duration_secs > 0.0 {
        succeeded as f64 / duration_secs
    } else {
        0.0
    };

    println!("\n{}", "=".repeat(60));
    println!("BENCHMARK RESULTS");
    println!("{}", "=".repeat(60));
    println!("Duration:        {:.2}s", duration_secs);
    println!("Succeeded:       {}/{}", succeeded, task_num);
    println!("Failed:          {}", task_num - succeeded as i32);
    println!("Throughput:      {:.2} tasks/sec", throughput);
    println!("{}\n", "=".repeat(60));
}

#[cfg(test)]
mod tests;
