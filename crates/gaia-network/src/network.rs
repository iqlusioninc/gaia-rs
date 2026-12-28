//! The connections with other nodes.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use p2p::node_info::{BLOCK_PROTOCOL, NodeInfoOther, P2P_PROTOCOL};
use p2p::{NodeInfo, NodeKey, ProtocolVersion, Reactor, Switch, SwitchConfig, SwitchError};
use tokio::runtime::Runtime;

/// How this node connects to others.
#[derive(Debug)]
pub struct Config {
    /// All must have the same.
    pub chain_id: String,
    /// The version of the application.
    pub app_version: u64,
    /// The name of the node, for the operators of others.
    pub moniker: String,
    /// Proves the identity of the node.
    pub key: NodeKey,
    /// Where others can connect, for example `tcp://0.0.0.0:26656`.
    pub listen: Option<String>,
    /// The nodes to stay connected with, as `id@host:port`.
    pub peers: Vec<String>,
    /// Whether several nodes may have the same IP address.
    pub allow_duplicate_ip: bool,
    /// Where clients can ask this node, for example `tcp://127.0.0.1:26657`. Others only
    /// see it.
    pub rpc: Option<String>,
}

/// Why the network does not start.
#[derive(Debug, thiserror::Error)]
pub enum StartError {
    /// No threads.
    #[error("start the network's threads: {0}")]
    Threads(#[from] std::io::Error),
    /// The configuration is wrong, or the address is not available.
    #[error("start the network: {0}")]
    Switch(SwitchError),
}

/// The running network. It stops when this is dropped.
pub struct Network {
    switch: Switch,
    runtime: Option<Runtime>,
}

impl fmt::Debug for Network {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "network of node {}", self.switch.node_id())
    }
}

impl Network {
    /// Connects to the peers, whose messages these reactors get.
    pub fn start(config: Config, reactors: Vec<Arc<dyn Reactor>>) -> Result<Self, StartError> {
        let info = NodeInfo {
            protocol_version: ProtocolVersion {
                p2p: P2P_PROTOCOL,
                block: BLOCK_PROTOCOL,
                app: config.app_version,
            },
            // Others refuse a node without an address. With `listen`, the switch
            // fills in the real one.
            listen_addr: match config.listen {
                Some(_) => String::new(),
                None => "tcp://0.0.0.0:0".into(),
            },
            network: config.chain_id,
            version: concat!("gaia-rs-", env!("CARGO_PKG_VERSION")).into(),
            moniker: config.moniker,
            other: NodeInfoOther {
                tx_index: if config.rpc.is_some() { "on" } else { "off" }.into(),
                rpc_address: config.rpc.unwrap_or_default(),
            },
            ..NodeInfo::default()
        };
        let switch = SwitchConfig {
            listen_address: config.listen,
            allow_duplicate_ip: config.allow_duplicate_ip,
            persistent_peers: config.peers,
            ..SwitchConfig::default()
        };
        let switch = Switch::new(switch, config.key, info).map_err(StartError::Switch)?;
        for reactor in reactors {
            switch.add_reactor(reactor).map_err(StartError::Switch)?;
        }
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .thread_name("network")
            // They check transactions, for which the application may need as much as
            // for a block.
            .thread_stack_size(8 << 20)
            .enable_all()
            .build()?;
        let network = Self {
            switch,
            runtime: Some(runtime),
        };
        if let Some(runtime) = &network.runtime {
            runtime
                .block_on(network.switch.start())
                .map_err(StartError::Switch)?;
        }
        Ok(network)
    }

    pub(crate) fn switch(&self) -> &Switch {
        &self.switch
    }

    /// Where others can connect, as `id@ip:port`, if this node listens.
    #[must_use]
    pub fn address(&self) -> Option<String> {
        self.switch.net_address().map(|address| address.to_string())
    }

    /// The number of connected nodes.
    #[must_use]
    pub fn peers(&self) -> usize {
        self.switch.peers().len()
    }
}

impl Drop for Network {
    fn drop(&mut self) {
        let Some(runtime) = self.runtime.take() else {
            return;
        };
        {
            let _context = runtime.enter();
            self.switch.stop();
        }
        runtime.shutdown_timeout(Duration::from_secs(2));
    }
}
