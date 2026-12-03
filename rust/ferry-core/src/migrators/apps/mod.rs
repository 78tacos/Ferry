//! Installed programs: reinstalled with winget on the new PC, or (experimentally) copied as-is.

mod app_record;
mod app_registry_finder;
mod applications;
mod known_winget_ids;

pub use app_record::AppRecord;
pub use app_registry_finder::ServiceRecord;
pub use applications::ApplicationsMigrator;
