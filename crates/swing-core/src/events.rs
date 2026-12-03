use serde::{Deserialize, Serialize};

use crate::types::ContainerStatus;

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    ServerStarted {
        version: String,
        url: String,
    },
    BootstrapStarted,
    BootstrapFinished {
        store_entries: u64,
    },
    PlaceCreated {
        place: String,
        tier: String,
    },
    PlaceExited {
        place: String,
        status: String,
    },
    ContainerCreated {
        container: String,
        place: String,
        tier: String,
    },
    ContainerState {
        container: String,
        status: ContainerStatus,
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
