//! What a torrent job is about to publish, stored before the first output is written.

use std::fmt;

use serde::{Deserialize, Serialize};

use super::InfoHash;
use crate::ItemId;
use crate::blob::{self, Blob, Kind};

const VERSION: u16 = 1;
/// Room for [`super::MAX_FILES`] files with their paths, and an output for each.
const MAX_PAYLOAD: usize = 64_000_000;

/// The folder, items and outputs of a publication. A restart writes the same outputs with
/// the same item ids, or takes back those that still hold what is recorded here.
#[derive(Clone, PartialEq, Eq)]
pub struct Reservation {
    /// The names of the category folder and of the job folder in it.
    pub category: String,
    pub folder: String,
    pub folder_id: ItemId,
    /// The path the client will report.
    pub storage: String,
    /// The folder `outputs` go below; empty when nothing is written.
    pub root: String,
    pub remote_id: String,
    /// The hash the account shows for the remote item.
    pub hash: InfoHash,
    pub files: Vec<ReservedFile>,
    pub outputs: Vec<ReservedOutput>,
}

/// Leaves out names and paths, which must not reach a log.
impl fmt::Debug for Reservation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Reservation")
            .field("folder_id", &self.folder_id)
            .field("files", &self.files.len())
            .field("outputs", &self.outputs.len())
            .finish_non_exhaustive()
    }
}

/// A file that becomes an item.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReservedFile {
    pub item: ItemId,
    /// Path components below the job folder.
    pub path: Vec<String>,
    pub size: u64,
    /// Its index in the torrent, when known.
    pub index: Option<u32>,
    pub remote_file_id: String,
    /// Its path in the remote item.
    pub remote_path: Vec<String>,
    /// What its verification was proved by; empty when it was not read.
    pub proof: String,
}

/// A file written for an Arr.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReservedOutput {
    pub path: String,
    pub item: ItemId,
    /// Set for a copy, which holds the item's bytes.
    pub size: Option<u64>,
    /// SHA-256 of the content.
    pub print: [u8; 32],
}

impl Reservation {
    /// A torrent reservation blob. Version 1 is the postcard tuple (category, folder, folder
    /// id, storage, root, remote id, 20 hash bytes, files, outputs).
    pub fn encode(&self) -> Result<Vec<u8>, blob::Error> {
        let v1 = (
            &self.category,
            &self.folder,
            self.folder_id,
            &self.storage,
            &self.root,
            &self.remote_id,
            self.hash.0,
            &self.files,
            &self.outputs,
        );
        blob::encode(
            Kind::TorrentReservation,
            VERSION,
            &postcard::to_stdvec(&v1)?,
        )
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, blob::Error> {
        let blob = Blob::parse(bytes)?;
        let payload = blob.expect(Kind::TorrentReservation, MAX_PAYLOAD)?;
        let (category, folder, folder_id, storage, root, remote_id, hash, files, outputs) =
            match blob.version {
                1 => postcard::from_bytes(&payload)?,
                version => {
                    return Err(blob::Error::UnsupportedVersion {
                        kind: Kind::TorrentReservation,
                        version,
                    });
                }
            };
        Ok(Self {
            category,
            folder,
            folder_id,
            storage,
            root,
            remote_id,
            hash: InfoHash(hash),
            files,
            outputs,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reservation_survives_storage_and_pins_its_bytes() {
        let id = |n: u8| ItemId(uuid::Uuid::from_bytes([n; 16]));
        let reservation = Reservation {
            category: "tv".into(),
            folder: "a".into(),
            folder_id: id(1),
            storage: "/s".into(),
            root: "/r".into(),
            remote_id: "7".into(),
            hash: InfoHash([2; 20]),
            files: vec![ReservedFile {
                item: id(3),
                path: vec!["b".into()],
                size: 200,
                index: Some(4),
                remote_file_id: "5".into(),
                remote_path: vec!["c".into()],
                proof: String::new(),
            }],
            outputs: vec![ReservedOutput {
                path: "/r/b".into(),
                item: id(3),
                size: None,
                print: [6; 32],
            }],
        };
        let bytes = reservation.encode().unwrap();
        assert_eq!(&bytes[..6], b"IDB\x05\x01\x00");
        assert_eq!(Reservation::decode(&bytes).unwrap(), reservation);

        // The version 1 layout, written out by hand. It must never change.
        let mut v1 = b"\x02tv\x01a\x10".to_vec();
        v1.extend([1; 16]);
        v1.extend(b"\x02/s\x02/r\x017");
        v1.extend([2; 20]);
        v1.extend(b"\x01\x10");
        v1.extend([3; 16]);
        v1.extend(b"\x01\x01b\xc8\x01\x01\x04\x015\x01\x01c\x00");
        v1.extend(b"\x01\x04/r/b\x10");
        v1.extend([3; 16]);
        v1.push(0);
        v1.extend([6; 32]);
        let stored = blob::encode(Kind::TorrentReservation, 1, &v1).unwrap();
        assert_eq!(Reservation::decode(&stored).unwrap(), reservation);

        let mut newer = bytes;
        newer[4] = 2;
        assert!(matches!(
            Reservation::decode(&newer),
            Err(blob::Error::UnsupportedVersion { version: 2, .. })
        ));
        assert!(!format!("{reservation:?}").contains("/r"));
    }
}
