pub mod doctor;
pub mod install_hooks;
pub mod install_skill;
pub mod ls;
pub mod read;
pub mod send;
pub mod wait;
pub mod watch;

/// An error that sets the exit code, for commands scripts branch on.
#[derive(Debug)]
pub struct Exit {
    pub code: i32,
    pub message: String,
}

/// `wait` and `send` gave up at their deadline; 124 as in coreutils `timeout`.
pub const EXIT_TIMEOUT: i32 = 124;
/// The target pane closed, or its agent exited.
pub const EXIT_GONE: i32 = 3;

impl std::fmt::Display for Exit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Exit {}
