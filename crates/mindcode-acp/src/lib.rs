//! The protocol side of MindCode that clients and session owners share: the
//! `_mindcode/*` extensions to ACP v1, where an owner listens, how one is
//! started, and the bridge behind `mindcode acp`.

mod auth;
mod bridge;
pub mod ext;
mod owner;

pub use bridge::{bridge, bridge_with_auth};
pub use owner::{
    call, call_with_timeout, create_run_dir, lock_path, new_session_id, notify, socket_path,
    stderr_path, valid_session_id, Owners,
};
