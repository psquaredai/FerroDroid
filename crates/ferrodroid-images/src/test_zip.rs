//! Builds small, uncompressed ZIP fixtures for offline tests. Entry names, types and
//! attributes can be set freely, including invalid ones the production code must reject.

const UNIX_HOST: u16 = 3;
const DOS_HOST: u16 = 0;

struct Entry {
    name: Vec<u8>,
    data: Vec<u8>,
    external: u32,
    host: u16,
    flags: u16,
    bad_crc: bool,
}

#[derive(Default)]
pub(crate) struct ZipBuilder {
    entries: Vec<Entry>,
}

impl ZipBuilder {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn raw(mut self, name: &str, data: &[u8], external: u32, host: u16) -> Self {
        self.entries.push(Entry {
            name: name.as_bytes().to_vec(),
            data: data.to_vec(),
            external,
            host,
            flags: 0,
            bad_crc: false,
        });
        self
    }

    /// Regular Unix file (`0644`).
    pub(crate) fn file(self, name: &str, data: &[u8]) -> Self {
        self.raw(name, data, 0o100_644 << 16, UNIX_HOST)
    }

    /// Regular Unix file with execute bits (`0755`).
    pub(crate) fn exec_file(self, name: &str, data: &[u8]) -> Self {
        self.raw(name, data, 0o100_755 << 16, UNIX_HOST)
    }

    /// Unix directory; `name` must end with `/`.
    pub(crate) fn dir(self, name: &str) -> Self {
        self.raw(name, b"", 0o040_755 << 16, UNIX_HOST)
    }

    /// File without Unix attributes, like the entries of GitHub source archives.
    pub(crate) fn dos_file(self, name: &str, data: &[u8]) -> Self {
        self.raw(name, data, 0, DOS_HOST)
    }

    /// Directory without Unix attributes (DOS directory bit set).
    pub(crate) fn dos_dir(self, name: &str) -> Self {
        self.raw(name, b"", 0x10, DOS_HOST)
    }

    pub(crate) fn symlink(self, name: &str, target: &str) -> Self {
        self.raw(name, target.as_bytes(), 0o120_777 << 16, UNIX_HOST)
    }

    /// Entry flagged as encrypted.
    pub(crate) fn encrypted(mut self, name: &str, data: &[u8]) -> Self {
        self = self.file(name, data);
        if let Some(last) = self.entries.last_mut() {
            last.flags |= 0x0001;
        }
        self
    }

    /// Regular file whose stored CRC-32 does not match its data, so `unzip` fails on it.
    pub(crate) fn file_with_bad_crc(mut self, name: &str, data: &[u8]) -> Self {
        self = self.file(name, data);
        if let Some(last) = self.entries.last_mut() {
            last.bad_crc = true;
        }
        self
    }

    pub(crate) fn build(&self) -> Vec<u8> {
        let mut out = Vec::new();
        let mut central = Vec::new();
        for entry in &self.entries {
            let offset = out.len() as u32;
            let mut crc = crc32(&entry.data);
            if entry.bad_crc {
                crc ^= 0xdead_beef;
            }
            let size = entry.data.len() as u32;
            let name_len = entry.name.len() as u16;

            put32(&mut out, 0x0403_4b50);
            put16(&mut out, 20); // version needed
            put16(&mut out, entry.flags);
            put16(&mut out, 0); // stored
            put16(&mut out, 0); // time
            put16(&mut out, 0x21); // date: 1980-01-01
            put32(&mut out, crc);
            put32(&mut out, size);
            put32(&mut out, size);
            put16(&mut out, name_len);
            put16(&mut out, 0); // extra length
            out.extend_from_slice(&entry.name);
            out.extend_from_slice(&entry.data);

            put32(&mut central, 0x0201_4b50);
            put16(&mut central, (entry.host << 8) | 20); // version made by
            put16(&mut central, 20); // version needed
            put16(&mut central, entry.flags);
            put16(&mut central, 0); // stored
            put16(&mut central, 0); // time
            put16(&mut central, 0x21); // date
            put32(&mut central, crc);
            put32(&mut central, size);
            put32(&mut central, size);
            put16(&mut central, name_len);
            put16(&mut central, 0); // extra length
            put16(&mut central, 0); // comment length
            put16(&mut central, 0); // disk number
            put16(&mut central, 0); // internal attributes
            put32(&mut central, entry.external);
            put32(&mut central, offset);
            central.extend_from_slice(&entry.name);
        }
        let cd_offset = out.len() as u32;
        let cd_size = central.len() as u32;
        out.extend_from_slice(&central);
        let count = self.entries.len() as u16;
        put32(&mut out, 0x0605_4b50);
        put16(&mut out, 0); // disk
        put16(&mut out, 0); // disk with central directory
        put16(&mut out, count);
        put16(&mut out, count);
        put32(&mut out, cd_size);
        put32(&mut out, cd_offset);
        put16(&mut out, 0); // comment length
        out
    }
}

fn put16(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

#[test]
fn crc32_matches_the_standard_check_value() {
    assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
}
