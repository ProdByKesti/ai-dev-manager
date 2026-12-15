//! Frontend-independent core foundation.

pub mod domain;
pub mod ipc;
pub mod settings;
pub mod storage;

/// Identifies the baseline process without claiming that services are running.
pub fn baseline_message() -> &'static str {
    "ADM core foundation"
}

#[cfg(test)]
mod tests {
    #[test]
    fn baseline_message_is_stable() {
        assert_eq!(super::baseline_message(), "ADM core foundation");
    }
}

pub mod process;
