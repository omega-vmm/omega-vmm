use crate::VfioError;
use std::fmt;
use std::io;

/// Why an operation on a function failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum FunctionError {
    /// A VFIO or iommufd operation failed.
    Vfio(VfioError),
    /// Opening `/dev/iommu` failed.
    Iommufd(iommufd_ioctls::IommufdError),
    /// Mapping a file into this process, or duplicating an eventfd, failed.
    Io(io::Error),
}

impl fmt::Display for FunctionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Vfio(e) => e.fmt(f),
            Self::Iommufd(e) => e.fmt(f),
            Self::Io(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for FunctionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Vfio(e) => Some(e),
            Self::Iommufd(e) => Some(e),
            Self::Io(e) => Some(e),
        }
    }
}

impl From<VfioError> for FunctionError {
    fn from(e: VfioError) -> Self {
        Self::Vfio(e)
    }
}

impl From<io::Error> for FunctionError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

/// The result of this crate's operations.
pub type Result<T> = std::result::Result<T, FunctionError>;
