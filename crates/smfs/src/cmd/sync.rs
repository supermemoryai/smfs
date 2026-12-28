//! `smfs sync` — ask a running daemon to force an immediate pull + push drain.

use anyhow::{Context, Result};
use clap::Args as ClapArgs;

use smfs_core::daemon::client::send_request;
use smfs_core::daemon::protocol::{Request, Response};

#[derive(ClapArgs, Debug)]
pub struct Args {
    /// Namespace of the mount. Defaults to the namespace from the nearest
    /// `.smfs` marker walking up from the current dir.
    pub namespace: Option<String>,
}

pub async fn run(args: Args) -> Result<()> {
    let namespace = super::status::resolve_namespace(args.namespace)?;
    let resp = send_request(&namespace, Request::Sync)
        .await
        .with_context(|| format!("sync for namespace '{namespace}'"))?;
    match resp {
        Response::SyncDone {
            pulled,
            pushed_pending,
        } => {
            println!("pulled: {pulled}");
            println!("pending push: {pushed_pending}");
            Ok(())
        }
        Response::Error { message } => anyhow::bail!("daemon error: {message}"),
        other => anyhow::bail!("unexpected response: {other:?}"),
    }
}
