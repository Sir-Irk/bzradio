//! One station process, one shared search allowance. Only an explicit
//! first installation may initialize the file. Missing state fails closed.
use super::{Error, Result};
use jiff::{Timestamp, civil::Date};
use std::{
    fs::File,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use tokio::{sync::OwnedMutexGuard, task::spawn_blocking};

const LIMIT: u8 = 100;

#[derive(Clone, Copy)]
struct Tally {
    reset: Date,
    used: u8,
}

impl Tally {
    fn line(self) -> String {
        format!("{} {:03}\n", self.reset, self.used)
    }

    fn read(path: &Path, reset: Date) -> Result<Self> {
        let mut text = String::new();
        File::open(path)
            .and_then(|file| file.take(32).read_to_string(&mut text))
            .map_err(|_| Error::Accounting)?;
        let (date, count) = text.split_once(' ').ok_or(Error::Accounting)?;
        let saved = Self {
            reset: date.parse().map_err(|_| Error::Accounting)?,
            used: count.trim_end().parse().map_err(|_| Error::Accounting)?,
        };
        if text != saved.line() || saved.used > LIMIT || saved.reset > reset {
            return Err(Error::Accounting);
        }
        Ok(if saved.reset == reset {
            saved
        } else {
            Self { reset, used: 0 }
        })
    }

    fn save(self, path: &Path) -> std::io::Result<()> {
        let dir = path.parent().unwrap();
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        tmp.write_all(self.line().as_bytes())?;
        tmp.as_file().sync_all()?;
        tmp.persist(path)?;
        File::open(dir)?.sync_all()
    }
}

#[derive(Clone)]
pub(super) struct Budget {
    pub(super) path: PathBuf,
    clock: Arc<dyn Fn() -> Result<Timestamp> + Send + Sync>,
    writer: Arc<tokio::sync::Mutex<()>>,
    exhausted: Arc<Mutex<Option<Date>>>,
}

impl Budget {
    pub(super) fn new(
        path: PathBuf,
        clock: impl Fn() -> Result<Timestamp> + Send + Sync + 'static,
    ) -> Self {
        Self {
            path,
            clock: Arc::new(clock),
            writer: Arc::default(),
            exhausted: Arc::default(),
        }
    }

    #[cfg(test)]
    pub(super) fn initialize(&self, used: u8) -> Result<()> {
        let tally = Tally {
            reset: self.reset()?,
            used,
        };
        File::create_new(&self.path)
            .and_then(|mut f| f.write_all(tally.line().as_bytes()))
            .map_err(|_| Error::Accounting)
    }

    pub(super) fn now(&self) -> Result<i64> {
        Ok((self.clock)()?.as_second())
    }

    // Tomorrow's civil date, never "now + 24 hours".
    pub(super) fn reset(&self) -> Result<Date> {
        (self.clock)()?
            .in_tz("America/Los_Angeles")
            .and_then(|now| now.date().tomorrow())
            .map_err(|_| Error::Accounting)
    }

    pub(super) async fn reserve(&self) -> Result<Reservation> {
        let writer = self.writer.clone().lock_owned().await;
        let budget = self.clone();
        spawn_blocking(move || {
            let reset = budget.reset()?;
            budget.check(reset)?;
            let prior = Tally::read(&budget.path, reset)?;
            if prior.used == LIMIT {
                return Err(Error::SearchExhausted);
            }
            Tally {
                reset,
                used: prior.used + 1,
            }
            .save(&budget.path)
            .map_err(|_| Error::Accounting)?;
            Ok(Reservation {
                prior,
                budget,
                writer: Some(writer),
            })
        })
        .await
        .map_err(|_| Error::Accounting)?
    }

    fn check(&self, reset: Date) -> Result<()> {
        if self
            .exhausted
            .lock()
            .unwrap()
            .is_some_and(|day| day >= reset)
        {
            return Err(Error::SearchExhausted);
        }
        Ok(())
    }

    // The provider can close the bucket early. Seal this day immediately,
    // then finish the serialized write even if the caller is cancelled.
    pub(super) async fn exhaust(&self, reset: Date) -> Result<()> {
        {
            let mut closed = self.exhausted.lock().unwrap();
            *closed = Some(reset.max(closed.unwrap_or(reset)));
        }
        let budget = self.clone();
        tokio::spawn(async move {
            let writer = budget.writer.clone().lock_owned().await;
            spawn_blocking(move || {
                let _writer = writer;
                // A late reply must not close tomorrow's allowance.
                if budget.reset()? == reset {
                    Tally { reset, used: LIMIT }
                        .save(&budget.path)
                        .map_err(|_| Error::Accounting)?;
                }
                Ok(())
            })
            .await
            .map_err(|_| Error::Accounting)?
        })
        .await
        .map_err(|_| Error::Accounting)?
    }
}

// The writer moves with the reservation until dispatch. If dropped before
// dispatch (including during spawn_blocking), roll back under the same lock.
// A crash or failed rollback can strand one slot but cannot grant a free one.
pub(super) struct Reservation {
    prior: Tally,
    budget: Budget,
    writer: Option<OwnedMutexGuard<()>>,
}

impl Reservation {
    pub(super) fn commit(mut self) -> Result<Date> {
        if self.budget.reset()? != self.prior.reset {
            return Err(Error::Accounting);
        }
        self.budget.check(self.prior.reset)?;
        self.writer.take();
        Ok(self.prior.reset)
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if let Some(writer) = self.writer.take() {
            let path = self.budget.path.clone();
            let prior = self.prior;
            spawn_blocking(move || {
                let _writer = writer;
                if prior.save(&path).is_err() {
                    log_error!("Could not return an unused YouTube search slot.");
                }
            });
        }
    }
}
