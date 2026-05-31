use std::{
    cell::RefCell,
    ops::Deref,
    path::{Path, PathBuf},
};

use dashmap::{DashMap, Entry};
use fxhash::FxBuildHasher;
use symphonia::core::audio::{AudioSpec, conv::FromSample};

#[derive(Default)]
pub struct Deduplicator {
    duplicates: DashMap<String, PathBuf, FxBuildHasher>,
}

impl Deduplicator {
    pub fn fingerprinter<'a>(&'a self, path: &'a Path) -> Fingerprinter<'a> {
        Fingerprinter {
            inner: chromaprint::Fingerprinter::new(chromaprint::Algorithm::Test5),
            path,
            dedup: self,
        }
    }
}

pub struct Fingerprinter<'a> {
    inner: chromaprint::Fingerprinter,
    path: &'a Path,
    dedup: &'a Deduplicator,
}

impl<'a> Fingerprinter<'a> {
    pub fn start(&mut self, spec: &AudioSpec) -> chromaprint::Result<()> {
        self.inner.start(
            spec.rate(),
            spec.channels()
                .count()
                .try_into()
                .map_err(|_| chromaprint::Error::InvalidChannelCount(u16::MAX))?,
        )
    }

    pub fn feed_samples<S>(&mut self, samples: &[S]) -> chromaprint::Result<()>
    where
        S: Copy,
        i16: FromSample<S>,
    {
        thread_local! {
            static I16_BUF: RefCell<Vec<i16>> = const { RefCell::new(Vec::new()) };
        }

        I16_BUF.with_borrow_mut(|buf| {
            buf.clear();
            buf.extend(samples.iter().copied().map(i16::from_sample));
            self.inner.feed(buf)
        })
    }

    pub fn finish(mut self) -> chromaprint::Result<Option<impl Deref<Target = PathBuf> + use<'a>>> {
        self.inner.finish()?;

        match self.dedup.duplicates.entry(self.inner.encode()) {
            Entry::Occupied(occupied_entry) => Ok(Some(occupied_entry.into_ref())),
            Entry::Vacant(vacant_entry) => {
                vacant_entry.insert(self.path.to_path_buf());
                Ok(None)
            }
        }
    }
}
