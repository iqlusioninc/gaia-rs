//! Answers clients of a node as the RPC server of CometBFT v0.38 does: over HTTP, with
//! arguments in the URL or as JSON-RPC, and over WebSocket, also with subscriptions.
//!
//! Requests and JSON are read and written by celestia-rs, whose server is a port of that
//! of Celestia's CometBFT fork. The routes and answers here are those of CometBFT.
//!
//! Not everything of CometBFT is here: there is no TLS, no CORS, no gRPC, none of the
//! routes that CometBFT calls unsafe, and no genesis document, because the node starts
//! from a snapshot.

mod encode;
mod index;
mod lenient;
mod routes;
mod server;

use std::fmt;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use ctypes::PubKey;
use gaia_execution::Queries;
use gaia_network::{Listener, View};
use rpc::EventBus;
use tokio::runtime::Runtime;

pub use index::Index;

/// How the server treats its clients. The default is CometBFT's.
#[derive(Debug, Clone)]
pub struct Config {
    /// Where clients can connect. Everyone who can may also ask for much, so this should
    /// not be a public address.
    pub listen: SocketAddr,
    /// How many connections there may be. Others wait.
    pub max_connections: usize,
    /// How many connections may have subscriptions.
    pub max_subscription_clients: usize,
    /// How many subscriptions each may have.
    pub max_subscriptions_per_client: usize,
    /// How many events wait for a slow client before it loses the subscription.
    pub event_buffer: usize,
    /// How long `broadcast_tx_commit` waits for the block.
    pub commit_timeout: Duration,
    /// How many requests a client may send as one.
    pub max_batch: usize,
    /// The size of a request.
    pub max_body: usize,
    /// How long a client may take to send a request.
    pub read_timeout: Duration,
}

impl Config {
    /// CometBFT's defaults.
    #[must_use]
    pub fn new(listen: SocketAddr) -> Self {
        Self {
            listen,
            max_connections: 900,
            max_subscription_clients: 100,
            max_subscriptions_per_client: 5,
            event_buffer: 200,
            commit_timeout: Duration::from_secs(10),
            max_batch: 10,
            max_body: 1_000_000,
            read_timeout: Duration::from_secs(10),
        }
    }
}

/// What the answers come from.
pub(crate) struct Env {
    config: Config,
    node: View,
    app: Arc<dyn Queries>,
    /// Of the validator, or else any.
    key: PubKey,
    index: Index,
    bus: Arc<EventBus>,
}

/// The server does not run.
#[derive(Debug, thiserror::Error)]
#[error("start the RPC server on {address}: {error}")]
pub struct StartError {
    address: SocketAddr,
    error: std::io::Error,
}

/// The running server. It stops when this is dropped, which must be before the program
/// ends.
pub struct Server {
    env: Arc<Env>,
    address: SocketAddr,
    runtime: Option<Runtime>,
}

impl fmt::Debug for Server {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "RPC server on {}", self.address)
    }
}

impl Server {
    /// Answers questions about the node and its application. `key` is what the node says
    /// that it signs with.
    pub fn start(
        config: Config,
        node: View,
        app: Arc<dyn Queries>,
        key: PubKey,
        index: Index,
    ) -> Result<Self, StartError> {
        let address = config.listen;
        let failed = |error| StartError { address, error };
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            // For all that waits for databases or the application.
            .max_blocking_threads(64)
            .thread_name("rpc")
            // Queries and checks may need as much as a block.
            .thread_stack_size(8 << 20)
            .enable_all()
            .build()
            .map_err(failed)?;
        let listener = runtime.block_on(tokio::net::TcpListener::bind(address));
        let listener = listener.map_err(failed)?;
        let address = listener.local_addr().map_err(failed)?;
        let env = Arc::new(Env {
            config,
            node,
            app,
            key,
            index,
            bus: Arc::default(),
        });
        runtime.spawn(server::serve(listener, Arc::clone(&env)));
        let server = Self {
            env,
            address,
            runtime: Some(runtime),
        };
        // The node may have stopped between the block and its index.
        let last = server.env.node.stores().heights().1;
        if last > 0 && !server.env.index.blocks.has(last).unwrap_or(true) {
            server.publish(last);
        }
        Ok(server)
    }

    /// Where it listens.
    #[must_use]
    pub fn address(&self) -> SocketAddr {
        self.address
    }

    /// Adds a block that the node executed to the index, and tells subscribers.
    pub fn publish(&self, height: i64) {
        let env = &*self.env;
        if let Err(error) = index::publish(env.node.stores(), &env.index, &env.bus, height) {
            tracing::error!(height, error, "failed to index a block");
        }
    }

    /// For [`Node::listen`](gaia_network::Node::listen): tells subscribers what happens
    /// in consensus.
    pub fn listener(&self) -> Listener {
        let bus = Arc::clone(&self.env.bus);
        Box::new(move |rs, event| index::publish_round(&bus, rs, event))
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_timeout(Duration::from_secs(5));
        }
    }
}

#[cfg(test)]
mod tests;
