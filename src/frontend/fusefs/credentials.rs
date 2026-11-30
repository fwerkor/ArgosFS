use super::*;

/// Copy credentials before releasing the kernel request buffer. In particular,
/// supplementary groups must not be looked up after a queued process exits.
pub(super) struct RequestIdentity {
    pub(super) uid: u32,
    pub(super) gid: u32,
    pub(super) groups: Vec<u32>,
}

impl RequestIdentity {
    pub(super) fn from_request(req: &Request) -> Self {
        Self {
            uid: req.uid(),
            gid: req.gid(),
            groups: request_groups(req),
        }
    }

    pub(super) fn uid(&self) -> u32 {
        self.uid
    }
    pub(super) fn gid(&self) -> u32 {
        self.gid
    }
}

pub(super) trait Credentials {
    fn uid(&self) -> u32;
    fn gid(&self) -> u32;
    fn groups(&self) -> Vec<u32>;
}

impl Credentials for Request {
    fn uid(&self) -> u32 {
        Request::uid(self)
    }
    fn gid(&self) -> u32 {
        Request::gid(self)
    }
    fn groups(&self) -> Vec<u32> {
        read_proc_status(self.pid())
            .and_then(|status| parse_status_groups_for_identity(&status, self.uid(), self.gid()))
            .unwrap_or_default()
    }
}

impl Credentials for RequestIdentity {
    fn uid(&self) -> u32 {
        self.uid
    }
    fn gid(&self) -> u32 {
        self.gid
    }
    fn groups(&self) -> Vec<u32> {
        self.groups.clone()
    }
}

pub(super) fn request_groups(req: &impl Credentials) -> Vec<u32> {
    let mut groups = req.groups();
    if !groups.contains(&req.gid()) {
        groups.push(req.gid());
    }
    groups.sort_unstable();
    groups.dedup();
    groups
}

#[cfg(test)]
pub(super) use crate::frontend::credentials::{parse_status_groups, parse_status_identity};
pub(in crate::frontend) use crate::frontend::credentials::{
    parse_status_groups_for_identity, read_proc_status,
};
