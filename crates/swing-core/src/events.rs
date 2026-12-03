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

impl Event {
    pub fn kind(&self) -> &'static str {
        match self {
            Event::ServerStarted { .. } => "server_started",
            Event::BootstrapStarted => "bootstrap_started",
            Event::BootstrapFinished { .. } => "bootstrap_finished",
            Event::PlaceCreated { .. } => "place_created",
            Event::PlaceExited { .. } => "place_exited",
            Event::ContainerCreated { .. } => "container_created",
            Event::ContainerState { .. } => "container_state",
            Event::ContainerExited { .. } => "container_exited",
            Event::Command { .. } => "command",
            Event::FsDenied { .. } => "fs_denied",
            Event::StoreWrite { .. } => "store_write",
            Event::PromotionRequested { .. } => "promotion_requested",
            Event::PromotionAccepted { .. } => "promotion_accepted",
            Event::PromotionRejected { .. } => "promotion_rejected",
        }
    }
}
