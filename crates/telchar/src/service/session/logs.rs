use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError};

pub(super) struct NodeLogs {
    sender: SyncSender<Vec<u8>>,
    truncated: bool,
}

impl NodeLogs {
    pub(super) fn new(sender: SyncSender<Vec<u8>>) -> Self {
        Self {
            sender,
            truncated: false,
        }
    }

    pub(super) fn send(&mut self, chunk: &[u8], cancelled: &AtomicBool) -> io::Result<()> {
        if cancelled.load(Ordering::Acquire) {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        if self.truncated {
            match self
                .sender
                .try_send(crate::shared_build::LIVE_LOG_TRUNCATION_MARKER.to_vec())
            {
                Ok(()) => self.truncated = false,
                Err(TrySendError::Full(_)) => return Ok(()),
                Err(TrySendError::Disconnected(_)) => return Ok(()),
            }
        }
        let maximum = nix_worker_protocol::MAXIMUM_STRUCTURED_FRAME_MESSAGE_BYTES;
        let message = chunk[..chunk.len().min(maximum)].to_vec();
        match self.sender.try_send(message) {
            Ok(()) => self.truncated = chunk.len() > maximum,
            Err(TrySendError::Full(_)) => self.truncated = true,
            Err(TrySendError::Disconnected(_)) => {}
        }
        Ok(())
    }

    pub(super) fn finish(self) -> bool {
        self.truncated
    }
}

pub(super) fn prefix(path: &[u8], chunk: &[u8]) -> Vec<u8> {
    let name = path.rsplit(|byte| *byte == b'/').next().unwrap_or(path);
    let name = name
        .iter()
        .position(|byte| *byte == b'-')
        .map_or(name, |index| &name[index + 1..]);
    let name = name.strip_suffix(b".drv").unwrap_or(name);
    let maximum = nix_worker_protocol::MAXIMUM_STRUCTURED_FRAME_MESSAGE_BYTES;
    let mut message = Vec::with_capacity((name.len() + chunk.len() + 3).min(maximum));
    message.push(b'[');
    message.extend_from_slice(name);
    message.extend_from_slice(b"] ");
    message.extend_from_slice(&chunk[..chunk.len().min(maximum.saturating_sub(message.len()))]);
    message
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saturated_node_logs_report_truncation_without_blocking_execution() {
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        let cancelled = AtomicBool::new(false);
        let mut logs = NodeLogs::new(sender);
        logs.send(b"first", &cancelled).unwrap();
        logs.send(b"discarded", &cancelled).unwrap();
        assert_eq!(receiver.recv().unwrap(), b"first");
        logs.send(b"later", &cancelled).unwrap();
        assert_eq!(
            receiver.recv().unwrap(),
            crate::shared_build::LIVE_LOG_TRUNCATION_MARKER
        );
        assert!(logs.finish());
    }

    #[test]
    fn concurrent_log_prefix_identifies_derivation() {
        assert_eq!(
            prefix(b"/nix/store/hash-some-package.drv", b"building\n"),
            b"[some-package] building\n"
        );
    }
}
