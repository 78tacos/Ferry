//! Network migration between two PCs on the same network, wire-compatible with Ferry 1.0: the new PC listens and
//! shows a pairing code, the old PC finds it (or is given its address), pairs over an encrypted channel, and streams
//! the package as the new PC restores it.

mod discovery;
mod firewall;
pub mod pairing_code;
mod secure_channel;
mod sessions;
#[cfg(test)]
mod tests;

pub use discovery::{
    DISCOVERY_PORT, DiscoveredPeer, DiscoveryClient, DiscoveryResponder, PeerAnnouncement, TRANSFER_PORT,
    broadcast_addresses, local_ipv4_addresses,
};
pub use firewall::TemporaryFirewallRule;
pub use secure_channel::{DataReader, DataWriter, ErrorMessage, MessageType, SecureChannel, StatusMessage};
pub use sessions::{
    HelloMessage, NetworkReceiver, ReceiverOptions, ReceiverSession, SelectionMessage, SenderSession, SenderStage,
};
