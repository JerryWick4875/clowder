#[derive(Debug)]
pub struct DaemonError {
    pub code: u8,
    pub message: String,
}

impl DaemonError {
    pub fn usage(message: impl Into<String>) -> Self {
        Self {
            code: 2,
            message: message.into(),
        }
    }

    pub fn runtime(message: impl Into<String>) -> Self {
        Self {
            code: 1,
            message: message.into(),
        }
    }
}
