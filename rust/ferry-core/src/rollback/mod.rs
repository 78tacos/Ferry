//! Every change a restore makes on the new PC is journaled so it can be undone. The journal format matches
//! Ferry 1.0, so either version can undo the other's migrations.

mod journal;
mod undo;

pub use journal::{ChangeJournal, JournalRecord, NullJournal, RollbackJournal, UndoInfo, UndoStatus, move_directory};
pub use undo::{discard, find, list, undo};

#[cfg(test)]
mod tests;
