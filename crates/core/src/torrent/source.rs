//! What a job asks a debrid service for, and its stored form.

use std::fmt;

use super::{Error, Magnet, Metainfo};
use crate::blob::{self, Blob, Kind};

const VERSION: u16 = 1;
/// Room for [`super::MAX_TORRENT_BYTES`], the trackers we add back and a magnet link.
const MAX_PAYLOAD: usize = 11_000_000;

/// A magnet link and, when the job started from a v1 torrent file, its sanitized form. It
/// is made only from parsed input, so everything in it is safe to forward.
#[derive(Clone, PartialEq, Eq)]
pub struct Source {
    magnet: Magnet,
    torrent: Option<Vec<u8>>,
}

/// Leaves out names and trackers, which must not reach a log.
impl fmt::Debug for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Source")
            .field("hash", &self.magnet.hash)
            .field("torrent", &self.torrent.is_some())
            .finish_non_exhaustive()
    }
}

impl From<Magnet> for Source {
    fn from(magnet: Magnet) -> Self {
        Self {
            magnet: magnet.public(),
            torrent: None,
        }
    }
}

impl From<&Metainfo> for Source {
    fn from(metainfo: &Metainfo) -> Self {
        Self {
            magnet: metainfo.magnet(),
            torrent: metainfo.sanitized(),
        }
    }
}

impl Source {
    pub const fn magnet(&self) -> &Magnet {
        &self.magnet
    }

    /// The sanitized torrent file. See [`Metainfo::sanitized`].
    pub fn torrent(&self) -> Option<&[u8]> {
        self.torrent.as_deref()
    }

    /// A torrent source blob. Version 1 is the postcard tuple (magnet link, whether every
    /// tracker was lost, optional torrent file). A change to what
    /// [`Metainfo::sanitized`] writes needs a new version, as reading compares with it.
    pub fn encode(&self) -> Result<Vec<u8>, blob::Error> {
        let v1 = (
            self.magnet.to_uri(),
            self.magnet.lost_trackers,
            self.torrent(),
        );
        let v1 = postcard::to_stdvec(&v1)?;
        blob::encode(Kind::TorrentSource, VERSION, &v1)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, blob::Error> {
        let blob = Blob::parse(bytes)?;
        let payload = blob.expect(Kind::TorrentSource, MAX_PAYLOAD)?;
        let (magnet, lost_trackers, torrent): (&str, bool, Option<&[u8]>) = match blob.version {
            1 => postcard::from_bytes(&payload)?,
            version => {
                return Err(blob::Error::UnsupportedVersion {
                    kind: Kind::TorrentSource,
                    version,
                });
            }
        };
        let magnet = Magnet {
            lost_trackers,
            ..Magnet::parse(magnet)?
        };
        if let Some(torrent) = torrent {
            let metainfo = Metainfo::read(torrent)?;
            if metainfo.hash != magnet.hash || metainfo.sanitized().as_deref() != Some(torrent) {
                return Err(Error::Malformed("its stored form was changed").into());
            }
        }
        Ok(Self {
            magnet,
            torrent: torrent.map(<[u8]>::to_vec),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::MAX_TORRENT_BYTES;
    use super::super::testing::{dict, info, int, text};
    use super::*;

    fn metainfo() -> Metainfo {
        let mut info = info(5);
        info.push(("length", int(5)));
        let input = dict([
            ("announce", text("http://t.example/announce")),
            ("comment", text("5ecre7")),
            ("info", dict(info)),
        ]);
        Metainfo::parse(&input).unwrap()
    }

    #[test]
    fn a_source_survives_storage_and_pins_its_bytes() {
        let metainfo = metainfo();
        let from_file = Source::from(&metainfo);
        assert_eq!(from_file.torrent(), metainfo.sanitized().as_deref());
        // The link alone no longer shows that its trackers were lost.
        let from_link = Source::from(Magnet {
            trackers: Vec::new(),
            lost_trackers: true,
            ..metainfo.magnet()
        });
        assert_eq!(from_link.torrent(), None);

        let bare = format!("magnet:?xt=urn:btih:{}&dn=pack", metainfo.hash);
        let tracked = format!("{bare}&tr=http%3A%2F%2Ft.example%2Fannounce");
        for (source, link) in [(from_link, bare), (from_file, tracked)] {
            let bytes = source.encode().unwrap();
            assert_eq!(&bytes[..6], b"IDB\x04\x01\x00");
            assert_eq!(Source::decode(&bytes).unwrap(), source);

            // The version 1 layout, written out by hand. It must never change.
            let mut v1 = vec![u8::try_from(link.len()).unwrap()];
            v1.extend(link.bytes());
            v1.push(u8::from(source.magnet().lost_trackers));
            match source.torrent() {
                None => v1.push(0),
                Some(torrent) => {
                    v1.extend([1, u8::try_from(torrent.len() % 128).unwrap() | 128]);
                    v1.push(u8::try_from(torrent.len() / 128).unwrap());
                    v1.extend(torrent);
                }
            }
            let stored = blob::encode(Kind::TorrentSource, 1, &v1).unwrap();
            assert_eq!(Source::decode(&stored).unwrap(), source);
        }
    }

    #[test]
    fn storage_refuses_newer_versions_and_broken_links() {
        let mut newer = Source::from(&metainfo()).encode().unwrap();
        newer[4] = 2;
        assert!(matches!(
            Source::decode(&newer),
            Err(blob::Error::UnsupportedVersion {
                kind: Kind::TorrentSource,
                version: 2
            })
        ));
        let v1 = postcard::to_stdvec(&("magnet:?dn=a", false, None::<&[u8]>)).unwrap();
        let broken = blob::encode(Kind::TorrentSource, 1, &v1).unwrap();
        assert!(matches!(
            Source::decode(&broken),
            Err(blob::Error::Torrent(_))
        ));
    }

    #[test]
    fn a_stored_torrent_must_be_the_sanitized_one_of_the_link() {
        let metainfo = metainfo();
        let clean = metainfo.sanitized().unwrap();
        let decode = |hash: &str, torrent: &[u8]| {
            let link = format!("magnet:?xt=urn:btih:{hash}");
            let v1 = postcard::to_stdvec(&(link, false, Some(torrent))).unwrap();
            Source::decode(&blob::encode(Kind::TorrentSource, 1, &v1).unwrap())
        };
        let hash = metainfo.hash.to_string();
        assert!(decode(&hash, &clean).is_ok());
        let commented = [b"d7:comment6:5ecre7", &clean[1..]].concat();
        assert_eq!(Metainfo::parse(&commented).unwrap(), metainfo);
        for (hash, torrent) in [
            (&*"0".repeat(40), &*clean),
            (&hash, &commented),
            (&hash, &[&*clean, b"\n"].concat()),
            (&hash, &clean[..clean.len() - 1]),
            (&hash, b""),
        ] {
            assert!(matches!(
                decode(hash, torrent),
                Err(blob::Error::Torrent(Error::Malformed(_)))
            ));
        }
    }

    #[test]
    fn the_largest_torrent_survives_storage() {
        let input = |filler: usize| {
            let mut info = info(5);
            info.extend([("length", int(5)), ("x", text(vec![b'x'; filler]))]);
            dict([
                ("announce", text("udp://t.example:1")),
                ("info", dict(info)),
            ])
        };
        let around = input(MAX_TORRENT_BYTES).len() - MAX_TORRENT_BYTES;
        let input = input(MAX_TORRENT_BYTES - around);
        let source = Source::from(&Metainfo::parse(&input).unwrap());
        // The tracker is written twice, so the forwarded file is over the upload limit.
        assert!(source.torrent().unwrap().len() > MAX_TORRENT_BYTES);
        assert_eq!(Source::decode(&source.encode().unwrap()).unwrap(), source);
    }

    #[test]
    fn debug_output_names_nothing() {
        let shown = format!("{:?}", Source::from(&metainfo()));
        assert!(
            !shown.contains("example") && !shown.contains("pack"),
            "{shown}"
        );
    }
}
