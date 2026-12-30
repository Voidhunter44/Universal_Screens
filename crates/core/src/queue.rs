//! The events waiting for the app. A plain channel grew without limit when the
//! app decoded more slowly than frames arrived, so this one throws stale frames
//! away.

use std::collections::VecDeque;
use std::sync::{Condvar, Mutex, PoisonError};

use crate::StreamEvent;

/// With this many frames waiting, a new keyframe replaces all of them.
const STALE_AFTER: usize = 4;
/// Never hold more than this many, keyframe or not.
const MAX_FRAMES: usize = 90;

#[derive(Default)]
pub(crate) struct EventQueue {
    state: Mutex<State>,
    arrived: Condvar,
}

#[derive(Default)]
struct State {
    events: VecDeque<StreamEvent>,
    frames: usize,
    /// Frames the app has taken or will never see.
    done: u64,
    /// Frames were cut mid-GOP: skip until a keyframe.
    resync: bool,
    closed: bool,
}

impl State {
    fn drop_frames(&mut self) {
        self.events.retain(|e| !matches!(e, StreamEvent::Frame { .. }));
        self.done += self.frames as u64;
        self.frames = 0;
    }
}

impl EventQueue {
    pub(crate) fn push(&self, event: StreamEvent) {
        let mut s = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if let StreamEvent::Frame { keyframe, .. } = event {
            if keyframe {
                if s.frames >= STALE_AFTER {
                    s.drop_frames();
                }
                s.resync = false;
            } else if s.frames >= MAX_FRAMES {
                s.drop_frames();
                s.resync = true;
            }
            if s.resync {
                s.done += 1;
                return;
            }
            s.frames += 1;
        }
        s.events.push_back(event);
        self.arrived.notify_one();
    }

    pub(crate) fn close(&self) {
        self.state.lock().unwrap_or_else(PoisonError::into_inner).closed = true;
        self.arrived.notify_all();
    }

    /// Block for the next event. With a frame comes the count to acknowledge.
    pub(crate) fn pop(&self) -> Option<(StreamEvent, Option<u64>)> {
        let mut s = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if let Some(event) = s.events.pop_front() {
                let mut done = None;
                if matches!(event, StreamEvent::Frame { .. }) {
                    s.frames -= 1;
                    s.done += 1;
                    done = Some(s.done);
                }
                return Some((event, done));
            }
            if s.closed {
                return None;
            }
            s = self.arrived.wait(s).unwrap_or_else(PoisonError::into_inner);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(pts: i64, keyframe: bool) -> StreamEvent {
        StreamEvent::Frame { pts_value: pts, pts_timescale: 30, keyframe, data: Vec::new() }
    }

    fn drain(q: &EventQueue) -> (Vec<i64>, u64) {
        q.close();
        let (mut seen, mut last) = (Vec::new(), 0);
        while let Some((event, done)) = q.pop() {
            if let StreamEvent::Frame { pts_value, .. } = event {
                seen.push(pts_value);
            }
            last = done.unwrap_or(last);
        }
        (seen, last)
    }

    #[test]
    fn a_keyframe_skips_a_backlog_and_keeps_other_events() {
        let q = EventQueue::default();
        q.push(StreamEvent::OpenKeyboard);
        for pts in 0..6 {
            q.push(frame(pts, pts == 0));
        }
        q.push(frame(6, true));
        assert_eq!(q.pop(), Some((StreamEvent::OpenKeyboard, None)));
        assert_eq!(drain(&q), (vec![6], 7));
    }

    #[test]
    fn a_short_queue_is_left_alone() {
        let q = EventQueue::default();
        q.push(frame(0, true));
        q.push(frame(1, false));
        q.push(frame(2, true));
        assert_eq!(drain(&q), (vec![0, 1, 2], 3));
    }

    #[test]
    fn without_keyframes_the_queue_is_still_bounded() {
        let q = EventQueue::default();
        for pts in 0..(MAX_FRAMES as i64 + 10) {
            q.push(frame(pts, false));
        }
        q.push(frame(1000, true));
        q.push(frame(1001, false));
        let (seen, done) = drain(&q);
        assert_eq!(seen, vec![1000, 1001]);
        assert_eq!(done, MAX_FRAMES as u64 + 12);
    }
}
