use crate::{
    errcode::BchError,
    locking::{Locked, SpinLockIrq, new_lock},
    message, os::kthread::Daemon,
    util::{futex::EventCount, errno::Errno, backref::BackRef},
    init::dev::Dev,
};
use cstruct_macros::{MaybeZeroable, Init, Late, TypeInfo};
use pin_init::pin_data;
use core::num::Wrapping;

#[pin_data]
#[derive(MaybeZeroable, TypeInfo, Init, Late)]
pub struct Resize {
    #[pin]
    #[init(Daemon::new())]
    thread: Daemon,
    #[pin]
    #[init(new_lock!(ResizeState::default()))]
    state: Locked<SpinLockIrq, ResizeState>,
    /// Woken when current request finishes or is superseded
    done: EventCount,
}

#[derive(Default)]
pub struct ResizeState {
    seq: Wrapping<u64>,
    status: ResizeStatus
}

#[derive(Clone, Copy)]
enum ResizeStatus {
    InProgress,
    Done(Result<(), BchError>)
}
impl Default for ResizeStatus {
    fn default() -> Self {
        Self::Done(Ok(()))
    }
}

impl Dev {
    pub fn resize_thread_start(&self) -> Result<(), BchError> {
        if self.resize.thread.started() {
            return Ok(());
        }

        let fs = self.fs();
        let ca = unsafe { BackRef::new(self) };
        let ret = self.resize.thread.start(
            format_args!("bch-resize/{}:{}", fs.name().to_str().unwrap_or("?"), self.dev_idx),
            move || { let _ = resize_thread(&ca, &ca.resize.thread); }
        );
        Ok(fs.log().err_msg(ret, message!("creating resize thread"))?)
    }
    pub fn resize_thread_stop(&self) {
        {
            let mut state = self.resize.state.lock();
            state.seq += 1;
            state.status = ResizeStatus::Done(Err(Errno::EINTR.into()))
        }
        self.resize.thread.stop();
        self.resize.done.wake();
    }
}

// May not block on StateLockWrite, as it could otherwise deadlock with device/fs going read-only
fn resize_thread(ca: &Dev, thread: &Daemon) {
    todo!()
}
