use std::io::{self, Write};

use md5::Md5;
use sha2::{Digest, Sha256};

use super::COMMAND_TIMEOUT;
use super::{validate_name, Command, Device, Error, Recording, RecordingStatus, Transport};

impl<T: Transport> Device<T> {
    /// Delete one recording whose Drive copy the caller has freshly verified.
    ///
    /// Re-read the local recording from the connected P1 and compare both
    /// digests. Check the caller's authorization just before sending the
    /// deletion command. An unconfirmed result needs a fresh catalog read.
    pub fn delete_verified_if(
        &mut self,
        name: &str,
        size_bytes: u64,
        sha256: &str,
        md5: &str,
        authorized: impl FnOnce() -> bool,
    ) -> Result<(), Error> {
        validate_name(name)?;
        if size_bytes == 0
            || size_bytes > u64::from(u32::MAX)
            || !valid_digest(sha256, 64)
            || !valid_digest(md5, 32)
        {
            return Err(Error::InvalidDeletionProof);
        }
        if self.info()?.firmware != [1, 4, 7] {
            return Err(Error::UnsupportedDeletionFirmware);
        }
        self.require_deletion_idle()?;
        let recording = self.deletion_entry(name)?;
        if u64::from(recording.size) != size_bytes {
            return Err(Error::DeletionCatalogMismatch);
        }

        let mut hashes = Digests::default();
        self.download(&recording, &mut hashes)?;
        if !hashes.matches(sha256, md5) {
            return Err(Error::DeletionHashMismatch);
        }
        if self.deletion_entry(name)? != recording {
            return Err(Error::DeletionCatalogMismatch);
        }
        self.require_deletion_idle()?;
        if !authorized() {
            return Err(Error::DeletionNotAuthorized);
        }

        // Exact UTF-8 name and acknowledgement documented by hidock-python (MIT).
        // https://github.com/thekb/hidock-python/blob/229b2e9629869baaadd2e9bc7593df0b297a651f/src/hidock/device.py#L163
        let sequence = self
            .request(Command::Delete, name.as_bytes())
            .map_err(unconfirmed)?;
        let body = self
            .receive(Command::Delete, sequence, COMMAND_TIMEOUT)
            .map_err(unconfirmed)?;
        let [code] = body.as_slice() else {
            return Err(unconfirmed(Error::Protocol(
                "invalid deletion acknowledgement",
            )));
        };
        self.pending = false;
        match code {
            0 => Ok(()),
            code => Err(Error::DeletionRejected(*code)),
        }
    }

    fn require_deletion_idle(&mut self) -> Result<(), Error> {
        if self.recording_status()? == RecordingStatus::Idle {
            Ok(())
        } else {
            Err(Error::DeletionWhileRecording)
        }
    }

    fn deletion_entry(&mut self, name: &str) -> Result<Recording, Error> {
        self.list()?
            .into_iter()
            .find(|recording| recording.name == name)
            .ok_or(Error::DeletionMissing)
    }
}

fn valid_digest(value: &str, len: usize) -> bool {
    value.len() == len && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn unconfirmed(error: Error) -> Error {
    Error::UnconfirmedDeletion(Box::new(error))
}

#[derive(Default)]
struct Digests {
    sha256: Sha256,
    md5: Md5,
}

impl Digests {
    fn matches(self, sha256: &str, md5: &str) -> bool {
        format!("{:x}", self.sha256.finalize()).eq_ignore_ascii_case(sha256)
            && format!("{:x}", self.md5.finalize()).eq_ignore_ascii_case(md5)
    }
}

impl Write for Digests {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.sha256.update(bytes);
        self.md5.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
