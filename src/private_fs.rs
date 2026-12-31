//! Files and folders only their owner may read. On Windows everything in the
//! user's own folders already is.

use std::fs::{DirBuilder, OpenOptions};

pub trait Private {
    /// Made for the owner alone, if it has to be made.
    fn private(&mut self) -> &mut Self;
}

impl Private for OpenOptions {
    fn private(&mut self) -> &mut Self {
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(self, 0o600);
        self
    }
}

impl Private for DirBuilder {
    fn private(&mut self) -> &mut Self {
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(self, 0o700);
        self
    }
}
