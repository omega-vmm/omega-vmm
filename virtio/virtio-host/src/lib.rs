//! Virtio devices under test: `driver` drives one, and `suite` holds the
//! tests every virtio device passes, the chips' and the VMM's alike.

#[doc(hidden)]
#[macro_export]
macro_rules! tests {
    ($module:ident, $arg:expr; $($test:ident,)*) => {
        $(
            #[test]
            fn $test() {
                $crate::suite::$module::$test($arg);
            }
        )*
    };
}

pub mod driver;
pub mod suite;

pub use driver::{Buf, Driver, Vq};
pub use suite::Virtio;
