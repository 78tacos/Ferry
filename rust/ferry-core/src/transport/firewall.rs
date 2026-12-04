//! Opens Windows Firewall for Ferry on the new PC while it waits, and closes it again afterwards.

use std::time::Duration;

use crate::error::CancelToken;
use crate::infrastructure::process::{self, OutputEncoding};
use crate::infrastructure::{elevation, log};

const RULE_NAME: &str = "Ferry migration (temporary)";
const NETSH_TIMEOUT: Duration = Duration::from_secs(60);

/// A program rule for this executable (it covers both TCP and UDP). Dropping it deletes the rule; that waits on
/// netsh, so drop it off the UI thread.
pub struct TemporaryFirewallRule {
    created: bool,
}

fn netsh(arguments: &str) -> Option<process::ProcessResult> {
    process::run_raw(
        process::system32("netsh.exe"),
        arguments,
        &CancelToken::new(),
        Some(NETSH_TIMEOUT),
        OutputEncoding::Oem,
    )
    .map_err(|e| log::debug(format!("netsh {arguments}: {e}")))
    .ok()
}

impl TemporaryFirewallRule {
    /// Deletes a leftover rule, then adds one for this process. Blocks until netsh returns. Without
    /// administrator rights nothing changes (Windows then asks the user, or the connection is refused).
    pub fn open() -> Self {
        let exe = match std::env::current_exe() {
            Ok(exe) if elevation::is_administrator() => exe,
            _ => return Self { created: false },
        };
        let exe = exe.to_string_lossy();
        if exe.contains('"') {
            return Self { created: false };
        }
        // Remove a leftover from a run that crashed, then add the rule.
        netsh(&format!("advfirewall firewall delete rule name=\"{RULE_NAME}\""));
        let added = netsh(&format!(
            "advfirewall firewall add rule name=\"{RULE_NAME}\" dir=in action=allow program=\"{exe}\" enable=yes profile=any"
        ));
        let created = match added {
            Some(result) if result.succeeded() => {
                log::info("Opened Windows Firewall for Ferry while waiting for the old PC");
                true
            }
            Some(result) => {
                log::warn(format!("Could not open the firewall: {}", result.combined_output().trim()));
                false
            }
            None => false,
        };
        Self { created }
    }
}

impl Drop for TemporaryFirewallRule {
    fn drop(&mut self) {
        if self.created {
            netsh(&format!("advfirewall firewall delete rule name=\"{RULE_NAME}\""));
            log::info("Closed the temporary firewall opening");
        }
    }
}
