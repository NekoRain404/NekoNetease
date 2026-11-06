//! Independent request epochs: reloading rows never owns the composer's busy state.
use std::sync::atomic::{AtomicU64, Ordering};

pub(super) struct Epoch(AtomicU64);

impl Epoch {
    pub(super) const fn new() -> Self {
        Self(AtomicU64::new(0))
    }
    pub(super) fn advance(&self) -> u64 {
        self.0.fetch_add(1, Ordering::Relaxed).wrapping_add(1)
    }
    pub(super) fn current(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
    pub(super) fn owns(&self, token: u64) -> bool {
        self.current() == token
    }
}

pub(super) struct Requests {
    pub(super) rows: Epoch,
    pub(super) replies: Epoch,
    pub(super) post: Epoch,
}
impl Requests {
    pub(super) const fn new() -> Self {
        Self { rows: Epoch::new(), replies: Epoch::new(), post: Epoch::new() }
    }
    pub(super) fn invalidate_composer(&self) {
        self.post.advance();
        self.replies.advance();
    }
}

#[cfg(test)]
mod tests {
    use super::Requests;

    #[test]
    fn refreshing_or_sorting_rows_does_not_orphan_an_inflight_post() {
        let requests = Requests::new();
        let post = requests.post.advance();
        requests.rows.advance();
        requests.rows.advance();
        assert!(requests.post.owns(post));
    }

    #[test]
    fn a_thread_switch_releases_old_operations_without_owning_the_new_composer() {
        let requests = Requests::new();
        let old_post = requests.post.advance();
        let old_floor = requests.replies.advance();
        requests.invalidate_composer();
        let new_post = requests.post.advance();
        assert!(!requests.post.owns(old_post));
        assert!(!requests.replies.owns(old_floor));
        assert!(requests.post.owns(new_post));
    }
}
