mod addr;
pub use self::addr::{
    BoundListenAddress, ConnectionAddress, GrpcTargetAddress, ListenAddress, ProcessCredentials,
    ProcessCredentialsError, ProcessIdentity,
};

/// Network clients.
pub mod client;
/// DNS resolution.
pub mod dns;
pub mod listener;
/// Network servers.
pub mod server;

mod resource;
pub use self::resource::{ConnectionOrientedSocketSpecification, SocketSpecification};

mod stream;
pub use self::stream::{Connection, Stream};

#[cfg(unix)]
pub mod unix;

/// Networking utilities.
pub mod util;
