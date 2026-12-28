//! `smfs status` — ask a running daemon for its current state.

use anyhow::{Context, Result};
use clap::Args as ClapArgs;

use smfs_core::daemon::client::send_request;
use smfs_core::daemon::protocol::{Request, Response};

#[derive(ClapArgs, Debug)]
pub struct Args {
    /// Namespace of the mount to query. Defaults to the namespace resolved
    /// from the nearest `.smfs` marker walking up from the current dir.
    pub namespace: Option<String>,

    /// Emit the raw JSON response instead of a formatted line.
    #[arg(long)]
    pub json: bool,
}

pub async fn run(args: Args) -> Result<()> {
    let namespace = resolve_namespace(args.namespace)?;
    let resp = send_request(&namespace, Request::Status)
        .await
        .with_context(|| format!("status for namespace '{namespace}'"))?;
    match resp {
        Response::Status {
            namespace,
            mount_path,
            pid,
            uptime_secs,
            queue_len,
            pull_enabled,
            user_id,
            user_name,
            org_name,
        } => {
            if args.json {
                let out = serde_json::json!({
                    "namespace": namespace,
                    "mount_path": mount_path,
                    "pid": pid,
                    "uptime_secs": uptime_secs,
                    "queue_len": queue_len,
                    "pull_enabled": pull_enabled,
                    "user_id": user_id,
                    "user_name": user_name,
                    "org_name": org_name,
                });
                println!("{}", serde_json::to_string(&out)?);
            } else {
                println!("namespace:    {namespace}");
                println!("mount path:   {mount_path}");
                println!("pid:          {pid}");
                println!("uptime:       {uptime_secs}s");
                println!("push queue:   {queue_len} pending");
                println!("pull enabled: {pull_enabled}");
                if let Some(u) = &user_name {
                    println!("user:         {u}");
                }
                if let Some(uid) = &user_id {
                    println!("user id:      {uid}");
                }
                if let Some(o) = &org_name {
                    println!("org:          {o}");
                }
            }
            Ok(())
        }
        Response::Error { message } => anyhow::bail!("daemon error: {message}"),
        other => anyhow::bail!("unexpected response: {other:?}"),
    }
}

pub(crate) fn resolve_namespace(explicit: Option<String>) -> Result<String> {
    if let Some(t) = explicit {
        return Ok(t);
    }
    let marker = super::marker::read_smfs_marker()
        .context("no --namespace given and no .smfs marker found in cwd ancestors")?;
    Ok(marker.namespace)
}
