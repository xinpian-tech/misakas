//! Standalone shared federation directory server (`SharedDirectoryService`).
//!
//! Sites publish resources to `POST /fed/v1/directory/resources` and discover resources via
//! `GET /fed/v1/directory/resources`.

use anyhow::Result;
use misakas::federation::SharedDirectoryService;
use std::net::SocketAddr;

#[tokio::main]
async fn main() -> Result<()> {
    let addr: SocketAddr = std::env::var("MISAKAS_DIRECTORY_LISTEN_ADDR")
        .unwrap_or_else(|_| "127.0.0.1:8700".into())
        .parse()?;
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let local = listener.local_addr()?;
    let app = SharedDirectoryService::new().router();
    eprintln!("misaka-directory listening on http://{local}");
    axum::serve(listener, app).await?;
    Ok(())
}
