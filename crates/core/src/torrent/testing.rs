//! Generated torrents for the tests of this module.

/// One bencoded value.
pub fn text(value: impl AsRef<[u8]>) -> Vec<u8> {
    let value = value.as_ref();
    [format!("{}:", value.len()).as_bytes(), value].concat()
}

pub fn int(value: i64) -> Vec<u8> {
    format!("i{value}e").into_bytes()
}

pub fn list(items: impl IntoIterator<Item = Vec<u8>>) -> Vec<u8> {
    let items: Vec<u8> = items.into_iter().flatten().collect();
    [b"l", &*items, b"e"].concat()
}

/// Writes the fields in the order given.
pub fn dict<'a>(fields: impl IntoIterator<Item = (&'a str, Vec<u8>)>) -> Vec<u8> {
    let fields = fields.into_iter().flat_map(|(k, v)| [text(k), v]);
    let fields: Vec<u8> = fields.flatten().collect();
    [b"d", &*fields, b"e"].concat()
}

pub fn path(names: &str) -> Vec<u8> {
    list(names.split('/').map(text))
}

pub fn file(names: &str, size: i64) -> Vec<u8> {
    dict([("length", int(size)), ("path", path(names))])
}

pub fn padding(size: i64) -> Vec<u8> {
    dict([
        ("attr", text("p")),
        ("length", int(size)),
        ("path", path(&format!(".pad/{size}"))),
    ])
}

/// The fields every v1 `info` has, for files of `total` bytes in all.
pub fn info(total: i64) -> Vec<(&'static str, Vec<u8>)> {
    // At most a few pieces, whatever the total.
    let piece = (total / 3).max(16_384);
    let pieces = total.unsigned_abs().div_ceil(piece.unsigned_abs());
    let pieces = usize::try_from(pieces).unwrap();
    vec![
        ("name", text("pack")),
        ("piece length", int(piece)),
        ("pieces", text(vec![7; pieces * 20])),
    ]
}

/// A torrent file around an `info` dictionary.
pub fn torrent(info: Vec<(&str, Vec<u8>)>) -> Vec<u8> {
    dict([("info", dict(info))])
}

pub fn single(size: i64) -> Vec<u8> {
    let mut info = info(size);
    info.push(("length", int(size)));
    torrent(info)
}

/// Several files with the given sizes, padding included in `total`.
pub fn pack(total: i64, files: impl IntoIterator<Item = Vec<u8>>) -> Vec<u8> {
    let mut info = info(total);
    info.push(("files", list(files)));
    torrent(info)
}
