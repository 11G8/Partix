use thiserror::Error;

#[derive(Error, Debug)]
pub enum ParqError {
    #[error("Disk not found: {0}")]
    DiskNotFound(String),

    #[error("System partition protected: {0}")]
    SystemPartitionProtected(String),

    #[error("Operation validation failed: {0}")]
    ValidationFailed(String),

    #[error("Platform operation failed: {0}")]
    Platform(String),

    #[error("Transaction failed: {0}")]
    Transaction(String),

    #[error("Not implemented yet: {0}")]
    NotImplemented(&'static str),

    #[error(transparent)]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, ParqError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_not_found_renders_korean_message() {
        let err = ParqError::DiskNotFound("Disk0".into());
        assert_eq!(err.to_string(), "Disk not found: Disk0");
    }

    #[test]
    fn system_partition_protected_renders() {
        let err = ParqError::SystemPartitionProtected("C:".into());
        assert_eq!(err.to_string(), "System partition protected: C:");
    }

    #[test]
    fn validation_failed_renders() {
        let err = ParqError::ValidationFailed("not enough free space".into());
        assert_eq!(err.to_string(), "Operation validation failed: not enough free space");
    }

    #[test]
    fn not_implemented_carries_static_str() {
        let err = ParqError::NotImplemented("partition::resize");
        assert_eq!(err.to_string(), "Not implemented yet: partition::resize");
    }

    #[test]
    fn io_error_uses_transparent_message() {
        let io = std::io::Error::new(std::io::ErrorKind::NotFound, "missing");
        let err: ParqError = io.into();
        assert_eq!(err.to_string(), "missing");
    }
}
