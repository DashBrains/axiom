//! Records and constants for jobs (ADR 0048).

use crate::Rights;
use crate::record::{Reader, Writer};

/// Rights on a handle returned by `job_create`: all five.
pub const RIGHTS: Rights = Rights::READ
    .union(Rights::WRITE)
    .union(Rights::ADMIN)
    .union(Rights::DUPLICATE)
    .union(Rights::TRANSFER);

pub const STATE_OPEN: u32 = 1;
pub const STATE_ENDING: u32 = 2;
pub const STATE_ENDED: u32 = 3;

pub const POLICY_EXECUTE: u32 = 1 << 0;
pub const POLICY_FOREIGN: u32 = 1 << 1;
pub const POLICY_AUDIT: u32 = 1 << 2;
pub const POLICY_AUDIT_RECOVERY: u32 = 1 << 3;
pub const POLICY_WALL_CLOCK: u32 = 1 << 4;
pub const POLICY_ALL: u32 = 0x1f;

/// Limits of a job, 32 bytes (ADR 0048).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct JobLimits {
    pub memory: u64,
    pub pinned: u64,
    pub cpu_weight: u32,
    pub cpu_limit: u32,
    pub highest_class: u32,
    pub latency_share: u32,
}

impl JobLimits {
    pub const SIZE: usize = 32;
    pub const UNLIMITED: Self = Self {
        memory: u64::MAX,
        pinned: u64::MAX,
        cpu_weight: 100,
        cpu_limit: u32::MAX,
        highest_class: 4,
        latency_share: 0,
    };

    pub fn encode(self) -> [u8; Self::SIZE] {
        let mut w = Writer::new();
        w.long(self.memory);
        w.long(self.pinned);
        w.word(self.cpu_weight);
        w.word(self.cpu_limit);
        w.word(self.highest_class);
        w.word(self.latency_share);
        w.finish()
    }

    pub fn decode(bytes: &[u8; Self::SIZE]) -> Self {
        let mut r = Reader::new(bytes);
        Self {
            memory: r.long(),
            pinned: r.long(),
            cpu_weight: r.word(),
            cpu_limit: r.word(),
            highest_class: r.word(),
            latency_share: r.word(),
        }
    }
}

/// Snapshot returned by `job_info`, 72 bytes (ADR 0048).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct JobInfo {
    pub limits: JobLimits,
    pub memory: u64,
    pub pinned: u64,
    pub cpu_time_ns: u64,
    pub state: u32,
    pub policy: u32,
    pub processes: u32,
    pub reserved: u32,
}

impl JobInfo {
    pub const SIZE: usize = 72;

    pub fn encode(self) -> [u8; Self::SIZE] {
        let mut w = Writer::new();
        w.put(self.limits.encode());
        for v in [self.memory, self.pinned, self.cpu_time_ns] {
            w.long(v);
        }
        for v in [self.state, self.policy, self.processes, self.reserved] {
            w.word(v);
        }
        w.finish()
    }

    pub fn decode(bytes: &[u8; Self::SIZE]) -> Self {
        let mut r = Reader::new(bytes);
        Self {
            limits: JobLimits::decode(&r.take()),
            memory: r.long(),
            pinned: r.long(),
            cpu_time_ns: r.long(),
            state: r.word(),
            policy: r.word(),
            processes: r.word(),
            reserved: r.word(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_and_info_layouts_match_adr_0048() {
        let l = JobLimits {
            memory: 1,
            pinned: 2,
            cpu_weight: 3,
            cpu_limit: 4,
            highest_class: 3,
            latency_share: 5,
        };
        let rl = l.encode();
        assert_eq!(JobLimits::decode(&rl), l);
        assert_eq!(&rl[0..8], &1_u64.to_le_bytes());
        assert_eq!(&rl[28..32], &5_u32.to_le_bytes());
        let i = JobInfo {
            limits: l,
            memory: 4096,
            pinned: 8192,
            cpu_time_ns: 99,
            state: STATE_OPEN,
            policy: POLICY_ALL,
            processes: 7,
            reserved: 0,
        };
        let ri = i.encode();
        assert_eq!(JobInfo::decode(&ri), i);
        assert_eq!(&ri[0..32], &rl);
        assert_eq!(&ri[32..40], &4096_u64.to_le_bytes());
        assert_eq!(&ri[56..60], &STATE_OPEN.to_le_bytes());
        assert_eq!(&ri[64..68], &7_u32.to_le_bytes());
    }
}
