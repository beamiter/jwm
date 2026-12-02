//! Release a flock when its critical section ends, even if fork/exec briefly
//! keeps another descriptor for the same open file description.
use rustix::{
    fd::{AsFd, BorrowedFd},
    fs::{self, FlockOperation},
};
use std::{io, ops::Deref};

pub(crate) struct ScopedFlock<Fd: AsFd> {
    fd: Option<Fd>,
}

impl<Fd: AsFd> ScopedFlock<Fd> {
    pub(crate) fn lock(fd: Fd, operation: FlockOperation) -> io::Result<Self> {
        fs::flock(&fd, operation)?;
        Ok(Self { fd: Some(fd) })
    }

    pub(crate) fn unlock(mut self) -> io::Result<Fd> {
        fs::flock(&*self, FlockOperation::Unlock)?;
        Ok(self.fd.take().expect("active flock has a descriptor"))
    }
}

impl<Fd: AsFd> Deref for ScopedFlock<Fd> {
    type Target = Fd;

    fn deref(&self) -> &Fd {
        self.fd.as_ref().expect("active flock has a descriptor")
    }
}

impl<Fd: AsFd> AsFd for ScopedFlock<Fd> {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.deref().as_fd()
    }
}

impl<Fd: AsFd> Drop for ScopedFlock<Fd> {
    fn drop(&mut self) {
        if let Some(fd) = &self.fd {
            // Do not leave the lease to the last inherited descriptor.
            let _ = fs::flock(fd, FlockOperation::Unlock);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs::File,
        path::PathBuf,
        time::{SystemTime, UNIX_EPOCH},
    };

    #[test]
    fn ending_the_critical_section_unlocks_despite_an_inherited_description() {
        struct Fixture(PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let fixture =
            Fixture(std::env::temp_dir().join(format!("jwm-flock-{}-{stamp}", std::process::id())));
        let original = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&fixture.0)
            .unwrap();
        let contender = File::open(&fixture.0).unwrap();
        // A duplicate shares the same open file description, just like a
        // descriptor inherited by a child between fork and exec.
        let inherited = original.try_clone().unwrap();
        let guard = ScopedFlock::lock(original, FlockOperation::NonBlockingLockExclusive).unwrap();
        let blocked = fs::flock(&contender, FlockOperation::NonBlockingLockExclusive);
        assert_eq!(blocked, Err(rustix::io::Errno::WOULDBLOCK));
        drop(guard);
        let _next = ScopedFlock::lock(contender, FlockOperation::NonBlockingLockExclusive).unwrap();
        assert!(inherited.metadata().is_ok());
    }
}
