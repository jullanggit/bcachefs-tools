use crate::{
    alloc::capacity::recalc_capacity, btree::iter::UpdateTriggerFlags, data::reconcile::work::ReconcileScan, errcode::{BchError, Errcode}, fs::Fs, init::dev::Dev, locking::{Locked, SpinLockIrq, new_lock}, message, os::{blkdev, kthread::{self, Daemon}}, prt, sb::members_format::Member, util::{Printbuf, backref::BackRef, errno::Errno, futex::EventCount, refcount::TryRefcount}
};
use bcachefs_futex::Sleep;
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
    events: EventCount,
}

#[derive(Default)]
pub struct ResizeState {
    seq: Wrapping<u16>,
    status: ResizeStatus
}

#[derive(Clone, Copy, PartialEq)]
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
            state.status = ResizeStatus::Done(Err(Errcode::cancelled.into()))
        }
        self.resize.thread.stop();
        self.resize.events.wake();
    }
    /// Kick resize and wait for it to complete or be superseded
    fn resize_kick(&self) -> Result<(), BchError> {
        let seq = {
            let mut state = self.resize.state.lock();

            state.seq += 1;
            state.status = ResizeStatus::InProgress;

           state.seq
        };

        self.resize.events.wake();

        match self.resize.events.wait_until(Sleep::KILLABLE, || {
            let state = self.resize.state.lock();

            if state.seq != seq {
                return Some(Err(Errcode::cancelled.into()));
            }

            match state.status {
                ResizeStatus::InProgress => None,
                ResizeStatus::Done(status) => Some(status),
            }
        }) {
            Ok(status) => status,
            Err(_) => Err(Errcode::cancelled.into())
        }
    }
}

impl Fs {
    pub fn dev_resize(&self, ca: &Dev, nbuckets: u64, err: &mut Printbuf) -> Result<(), BchError> {
        {
            let state = self.state_lock_write();

            self.dev_resize_validate_target(ca, nbuckets, err)?;

            ca.resize_thread_start()?;
            self.resize_set_target(ca, nbuckets)?;
        }

        let ret = ca.resize_kick();
        match ret {
            Err(e) if e.matches(Errcode::cancelled) => prt!(err, "Resize request superseded by a newer target\n"),
            Err(_) => prt!(err, "Resize worker failed; see kernel log for details\n"),
            Ok(()) => {}
        }
        ret
    }

    fn dev_resize_validate_target(&self, ca: &Dev, nbuckets: u64, err: &mut Printbuf) -> Result<(), BchError> {
        self.state_lock.assert_held_any();

        self.resize_validate_target_invariants(nbuckets, ca.mi.get().first_bucket, ca.mi.get().resize_on_mount, err)?;

        /* runtime / non-sb state dependent checks */
        let bucket_size = u64::from(ca.mi.get().bucket_size);
        if let Some(ca) = ca.io_ref_read.tryget() {
            let capacity = blkdev::capacity(ca.bdev());
            if capacity < bucket_size * nbuckets {
                prt!(err, "New size {} larger than device size {}\n", bucket_size * nbuckets, capacity);
                return self.throw(Errcode::device_size_too_small);
            }
        }

        Ok(())
    }
    /// Validate resize target_nbuckets against static or exclusively superblock-dependent state.
    /// Additional, runtime-dependent checks are done in Fs::dev_resize_validate_target().
    fn resize_validate_target_invariants(&self, target_nbuckets: u64, first_bucket: u16, resize_on_mount: bool, err: &mut Printbuf) -> Result<(), BchError> {
       /*
        * resize_on_mount and a resize target are mutually exclusive: an
        * unexpanded image is grown by mounting it, not by an explicit resize.
        */
       if resize_on_mount {
           prt!(err, "resize target with resize_on_mount set");
           return self.throw(Errcode::EINVAL_dev_resize_on_mount);
       }

       let min = u64::from(first_bucket) + u64::from(Member::MIN_NBUCKETS);
        if target_nbuckets < min {
           prt!(err, "resize target too small ({target_nbuckets}, min {min})");
           return self.throw(Errcode::device_size_too_small);
       }

       if target_nbuckets > u64::from(Member::NBUCKETS_MAX) {
           prt!(err, "resize target too big ({}, max {})\n", target_nbuckets, Member::NBUCKETS_MAX);
           return self.throw(Errcode::device_size_too_big);
       }

       Ok(())
    }

    fn resize_set_target(&self, ca: &Dev, nbuckets: u64) -> Result<(), BchError> {
        self.state_lock.assert_held_any();

        let mut sb = self.sb_lock();
        sb.fs_member_mut(ca.dev_idx.into()).target_nbuckets = nbuckets.into();
        self.write_super_ret(&mut sb)
    }

    fn dev_grow(&self, ca: &Dev, nbuckets: u64, stop: impl Fn() -> bool, err: &mut Printbuf) -> Result<(), BchError> {
        let state = self.state_lock_write_unless(stop).ok_or(Errcode::cancelled)?;

        let old_nbuckets = ca.mi.get().nbuckets;

        if ca.removing() {
            return self.throw(Errcode::device_has_been_removed);
        }
        self.dev_resize_validate_target(ca, nbuckets, err)?;
        assert!(old_nbuckets <= nbuckets);

        let wakeup_reconcile_pending = nbuckets > old_nbuckets;
        let s = ReconcileScan::Pending;
        if wakeup_reconcile_pending {
            self.request_scan(s, false)?;
        }

        ca.buckets_resize(&state, nbuckets)
            .inspect_err(|e| prt!(err, "buckets_resize() error: {}\n", e))?;

        /*
         * The new range comes into the alloc btree as holes - free buckets - and
         * may hold a backup superblock that was past the old end. It has to be
         * marked before the range goes into freespace, and marking needs
         * nbuckets to cover it (the alloc trigger refuses buckets past the end).
         * So mark with freespace not initialized, as device add does: the alloc
         * trigger doesn't expect the new range in freespace yet, and the
         * allocator steers clear of superblock buckets (is_superblock_bucket()).
         * dev_freespace_init() sets it again; after a crash, mount
         * initializes freespace for the whole device.
         */
        let freespace_initialized = ca.mi.get().freespace_initialized;

        {
            let mut sb = self.sb_lock();
            let m = sb.fs_member_mut(ca.dev_idx.into());
            m.nbuckets = nbuckets.into();
            m.set_freespace_initialized(false);

            self.write_super(&mut sb);
        }

        self.trans_mark_dev_sb(ca, UpdateTriggerFlags::TRANSACTIONAL)
            .inspect_err(|e| prt!(err, "trans_mark_dev_sb() error: {}\n", e))?;

        if freespace_initialized {
            ca.resize_alloc(old_nbuckets, nbuckets)
                .inspect_err(|e| prt!(err, "resize_alloc() error: {}\n", e))?;

            self.write_super(&mut self.sb_lock());
        }

        recalc_capacity(self);

        if wakeup_reconcile_pending {
            self.request_scan(s, true)?;
        }
        Ok(())
    }
}

// May not block on StateLockWrite, as it could otherwise deadlock with device/fs going read-only
fn resize_thread(ca: &Dev, thread: &Daemon) {
    kthread::set_freezable();
    let stop = || thread.should_stop();

    let fs = ca.fs();

    let mut seq;

    loop {
        thread.sleep_until_on(&ca.resize.events, ||  ca.resize.state.lock().status == ResizeStatus::InProgress);
        if thread.should_stop() {
            break;
        }

        seq = ca.resize.state.lock().seq;
        let nbuckets = ca.mi.get().nbuckets;
        let target_nbuckets = ca.mi.get().target_nbuckets;

        let mut err = Printbuf::new();

        let ret = if target_nbuckets == ca.mi.get().nbuckets {
            Ok(())
        } else if target_nbuckets > nbuckets {
            fs.dev_grow(ca, target_nbuckets, stop, &mut err)
        } else {
            // fs.dev_shrink(ca, target_nbuckets, stop, &mut err)
            todo!()
        };

        let mut state = ca.resize.state.lock();
        if state.seq == seq {
            state.status = ResizeStatus::Done(ret);
            drop(state);

            if ret.is_err_and(|e| !e.matches(Errcode::cancelled)) {
                let _ = ca.log().err_msg(ret, message!("{err}"));
            }
            ca.resize.events.wake();
        }
    }
}
