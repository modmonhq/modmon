use crate::domain::error::MmError;

pub(in crate::app::ports) fn no_store() -> MmError {
    MmError::Target {
        message: "this host runs no member of a managed secret store".to_owned(),
    }
}

pub(in crate::app::ports) fn no_values() -> MmError {
    MmError::Environment {
        message: "this connection cannot read or stage secrets and variables".to_owned(),
    }
}

pub(in crate::app::ports) fn no_recreate() -> MmError {
    MmError::Environment {
        message: "this connection cannot recreate a service".to_owned(),
    }
}
