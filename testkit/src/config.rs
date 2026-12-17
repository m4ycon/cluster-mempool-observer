use crate::node::rpc_config;
use bitcoind::BitcoinD;
use observer::infra::config::{Config, ZmqConfig};

const INERT_ZMQ_ENDPOINT: &str = "tcp://127.0.0.1:1";

pub fn inert_zmq_config() -> ZmqConfig {
    ZmqConfig {
        blocks_endpoint: INERT_ZMQ_ENDPOINT.into(),
        sequence_endpoint: INERT_ZMQ_ENDPOINT.into(),
    }
}

pub fn get_config_with_zmq(node: &BitcoinD, zmq: ZmqConfig) -> Config {
    Config {
        zmq,
        ..get_config_with_rpc_config(node)
    }
}

pub fn get_config_with_rpc_config(node: &BitcoinD) -> Config {
    Config {
        rpc: rpc_config(node),
        zmq: inert_zmq_config(),
        poll_interval_secs: 1,
        ..Config::default()
    }
}
