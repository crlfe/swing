use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    ServerStarted {
        version: String,
    },
    BootstrapStarted,
    BootstrapFinished {
        store_entries: u64,
    },
    NodeCreated {
        node: String,
        kind: String,
    },
    NodeExited {
        node: String,
        status: String,
    },
    ContainerCreated {
        container: String,
        node: String,
        node_kind: String,
    },
    ContainerExited {
        container: String,
        code: i32,
    },
    Command {
        container: String,
        argv: Vec<String>,
    },
    FsDenied {
        container: String,
        reason: String,
    },
    StoreWrite {
        path: String,
        container: String,
    },
    PromotionRequested {
        paths: Vec<String>,
    },
    PromotionAccepted {
        paths: Vec<String>,
    },
    PromotionRejected {
        paths: Vec<String>,
        reason: String,
    },
}
