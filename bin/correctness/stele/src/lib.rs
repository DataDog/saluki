//! A common, simplified representation for various types of telemetry data.

#![deny(warnings)]
#![deny(missing_docs)]

mod events;
pub use self::events::*;

mod latest;
pub use self::latest::*;

mod logs;
pub use self::logs::*;

mod metrics;
pub use self::metrics::*;

mod request;
pub use self::request::*;

mod service_checks;
pub use self::service_checks::*;

mod traces;
pub use self::traces::*;
