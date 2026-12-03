//! A `newc` cpio archive, the format the kernel unpacks an initramfs from.
//! Only what a microVM's initramfs needs: directories, regular files and
//! device nodes, owned by root, with a fixed timestamp.

pub(crate) struct Cpio {
    bytes: Vec<u8>,
    inode: u32,
}

const S_IFDIR: u32 = 0o040000;
const S_IFREG: u32 = 0o100000;
const S_IFCHR: u32 = 0o020000;

impl Cpio {
    pub(crate) fn new() -> Self {
        Self {
            bytes: Vec::new(),
            inode: 0,
        }
    }

    pub(crate) fn directory(&mut self, name: &str, permissions: u32) {
        self.entry(name, S_IFDIR | permissions, (0, 0), &[]);
    }

    pub(crate) fn file(&mut self, name: &str, permissions: u32, data: &[u8]) {
        self.entry(name, S_IFREG | permissions, (0, 0), data);
    }

    pub(crate) fn char_device(&mut self, name: &str, permissions: u32, major: u32, minor: u32) {
        self.entry(name, S_IFCHR | permissions, (major, minor), &[]);
    }

    fn entry(&mut self, name: &str, mode: u32, rdev: (u32, u32), data: &[u8]) {
        self.inode += 1;
        let nlink = if mode & S_IFDIR != 0 { 2 } else { 1 };
        let header = format!(
            "070701{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}",
            self.inode,
            mode,
            0,
            0,
            nlink,
            0,
            data.len(),
            0,
            0,
            rdev.0,
            rdev.1,
            name.len() + 1,
            0
        );
        self.bytes.extend_from_slice(header.as_bytes());
        self.bytes.extend_from_slice(name.as_bytes());
        self.bytes.push(0);
        self.pad();
        self.bytes.extend_from_slice(data);
        self.pad();
    }

    fn pad(&mut self) {
        while !self.bytes.len().is_multiple_of(4) {
            self.bytes.push(0);
        }
    }

    /// The archive, with its trailer, padded to whole 512-byte blocks.
    pub(crate) fn finish(mut self) -> Vec<u8> {
        self.inode = 0;
        self.entry("TRAILER!!!", 0, (0, 0), &[]);
        self.bytes.resize(self.bytes.len().div_ceil(512) * 512, 0);
        self.bytes
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// `(name, mode, rdev, data)`.
    pub(crate) type Entry = (String, u32, (u32, u32), Vec<u8>);

    /// Every entry, by parsing the archive back.
    pub(crate) fn entries(mut bytes: &[u8]) -> Vec<Entry> {
        let field = |header: &[u8], index: usize| {
            let start = 6 + index * 8;
            u32::from_str_radix(std::str::from_utf8(&header[start..start + 8]).unwrap(), 16)
                .unwrap()
        };
        let align = |n: usize| n.div_ceil(4) * 4;
        let mut entries = Vec::new();
        loop {
            assert_eq!(&bytes[..6], b"070701");
            let header = &bytes[..110];
            let size = field(header, 6) as usize;
            let name_size = field(header, 11) as usize;
            let name = std::str::from_utf8(&bytes[110..110 + name_size - 1])
                .unwrap()
                .to_owned();
            assert_eq!(bytes[110 + name_size - 1], 0);
            let data_start = align(110 + name_size);
            if name == "TRAILER!!!" {
                return entries;
            }
            let data = bytes[data_start..data_start + size].to_vec();
            entries.push((
                name,
                field(header, 1),
                (field(header, 9), field(header, 10)),
                data,
            ));
            bytes = &bytes[align(data_start + size)..];
        }
    }

    #[test]
    fn the_archive_parses_back_entry_by_entry() {
        let mut cpio = Cpio::new();
        cpio.directory("dev", 0o755);
        cpio.char_device("dev/console", 0o600, 5, 1);
        cpio.file("init", 0o555, b"\x7fELF and more");
        cpio.file("odd", 0o444, b"abc");
        let bytes = cpio.finish();
        assert_eq!(bytes.len() % 512, 0);
        let entries = entries(&bytes);
        assert_eq!(
            entries,
            [
                ("dev".to_owned(), 0o040755, (0, 0), vec![]),
                ("dev/console".to_owned(), 0o020600, (5, 1), vec![]),
                (
                    "init".to_owned(),
                    0o100555,
                    (0, 0),
                    b"\x7fELF and more".to_vec()
                ),
                ("odd".to_owned(), 0o100444, (0, 0), b"abc".to_vec()),
            ]
        );
    }
}
