use std::collections::VecDeque;

const MAX_BATCH: usize = 64 * 1024;
const MAX_BUFFER: usize = 2 * 1024 * 1024;
const MAX_LINES: usize = 8192;

/// Keep unacknowledged lines so an interrupted POST retries exactly the same offsets.
#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct Logs {
    pending: VecDeque<String>,
    bytes: usize,
    truncated: bool,
    pub offset: usize,
}

impl Logs {
    pub fn push(&mut self, line: String) {
        if self.truncated {
            return;
        }
        if line.len() > MAX_BATCH
            || self.bytes + line.len() > MAX_BUFFER
            || self.pending.len() >= MAX_LINES
        {
            self.truncated = true;
            self.pending
                .push_back("[worker] remaining log output truncated".to_owned());
            return;
        }
        self.bytes += line.len();
        self.pending.push_back(line);
    }

    pub fn batch(&self) -> Vec<String> {
        let mut bytes = 0;
        self.pending
            .iter()
            .take_while(|line| {
                bytes += line.len();
                bytes <= MAX_BATCH
            })
            .cloned()
            .collect()
    }

    pub fn acknowledge(&mut self, offset: usize, sent: usize) -> Result<(), String> {
        if offset < self.offset || offset > self.offset + sent || sent > self.pending.len() {
            return Err("invalid log acknowledgement".into());
        }
        for line in self.pending.drain(..offset - self.offset) {
            self.bytes = self.bytes.saturating_sub(line.len());
        }
        self.offset = offset;
        Ok(())
    }

    pub fn empty(&self) -> bool {
        self.pending.is_empty()
    }

    // The previous process may have uploaded several batches before crashing.
    pub fn resume(&mut self, offset: usize) -> Result<(), String> {
        self.acknowledge(offset, self.pending.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retries_survive_partial_ack_and_concurrent_append() {
        let mut logs = Logs::default();
        logs.push("a".into());
        logs.push("b".into());
        let batch = logs.batch();
        logs.push("c".into());
        assert!(logs.acknowledge(3, batch.len()).is_err());
        logs.acknowledge(1, batch.len()).unwrap();
        assert_eq!(logs.batch(), vec!["b", "c"]);
        assert!(logs.acknowledge(0, 2).is_err());
        logs.acknowledge(3, 2).unwrap();
        assert!(logs.empty());
    }

    #[test]
    fn bounds_queue_and_marks_loss_once() {
        let mut logs = Logs::default();
        for _ in 0..MAX_LINES + 5 {
            logs.push("x".into());
        }
        assert_eq!(logs.batch().len(), MAX_LINES + 1);
        assert!(logs.batch().last().unwrap().contains("truncated"));
    }
}
