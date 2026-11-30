//! Stage bounded asset frames on disk so delivery owns no mirror state.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Seek, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{Value, json};

use crate::images::{ImageItem, base64_encode};

pub(crate) const ASSET_PART: &str = "notifications/figmog/asset-part";
const CHUNK_BYTES: usize = 512 * 1024;

pub(crate) struct Spool(File);

impl Spool {
    pub(crate) fn create(directory: &Path) -> io::Result<Self> {
        let mut random = [0; 16];
        SystemRandom::new()
            .fill(&mut random)
            .map_err(|_| io::Error::other("could not generate an asset spool name"))?;
        let path = directory.join(format!(".asset-spool-{:032x}", u128::from_ne_bytes(random)));
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        // Unlink it before writing anything. The descriptor alone keeps
        // the spool alive, including across a fresh pull of this mirror.
        fs::remove_file(path)?;
        Ok(Self(file))
    }

    pub(crate) fn append(&mut self, item: ImageItem) -> io::Result<()> {
        let mut part = |params: Value| {
            serde_json::to_writer(
                &mut self.0,
                &json!({"jsonrpc": "2.0", "method": ASSET_PART, "params": params}),
            )?;
            self.0.write_all(b"\n")
        };
        if let Some(error) = item.error {
            return part(json!({"subject": item.subject, "error": error}));
        }
        if item.bytes.is_empty() {
            return part(json!({"subject": item.subject, "data": ""}));
        }
        for chunk in item.bytes.chunks(CHUNK_BYTES) {
            part(json!({"subject": item.subject, "data": base64_encode(chunk)}))?;
        }
        Ok(())
    }

    pub(crate) fn finish(mut self) -> io::Result<File> {
        self.0.rewind()?;
        Ok(self.0)
    }
}
