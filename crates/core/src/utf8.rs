//! Incremental UTF-8 validation and lossy decoding across arbitrary byte chunks.

#[derive(Default)]
pub(crate) struct Utf8Stream {
    pending: [u8; 4],
    pending_len: usize,
}

impl Utf8Stream {
    pub(crate) fn push_strict(&mut self, chunk: &[u8]) -> Result<(), std::string::FromUtf8Error> {
        self.push(chunk, |part| match part {
            Ok(_) => Ok(()),
            Err(bad) => Err(String::from_utf8(bad.to_vec()).unwrap_err()),
        })
    }

    pub(crate) fn finish_strict(&mut self) -> Result<(), std::string::FromUtf8Error> {
        if self.pending_len > 0 {
            let len = std::mem::take(&mut self.pending_len);
            return Err(String::from_utf8(self.pending[..len].to_vec()).unwrap_err());
        }
        Ok(())
    }

    pub(crate) fn decode_lossy(&mut self, chunk: &[u8], out: &mut String) {
        out.clear();
        let _ = self.push::<std::convert::Infallible>(chunk, |part| {
            match part {
                Ok(s) => out.push_str(s),
                Err(_) => out.push('\u{FFFD}'),
            }
            Ok(())
        });
    }

    pub(crate) fn finish_lossy(&mut self, out: &mut String) {
        out.clear();
        if self.pending_len > 0 {
            self.pending_len = 0;
            out.push('\u{FFFD}');
        }
    }

    fn push<E>(
        &mut self,
        mut chunk: &[u8],
        mut emit: impl FnMut(Result<&str, &[u8]>) -> Result<(), E>,
    ) -> Result<(), E> {
        while self.pending_len > 0 {
            let take = (4 - self.pending_len).min(chunk.len());
            self.pending[self.pending_len..self.pending_len + take].copy_from_slice(&chunk[..take]);
            let total = self.pending_len + take;
            match std::str::from_utf8(&self.pending[..total]) {
                Ok(s) => {
                    emit(Ok(s))?;
                    chunk = &chunk[take..];
                    self.pending_len = 0;
                }
                Err(e) if e.valid_up_to() > 0 => {
                    let valid = std::str::from_utf8(&self.pending[..e.valid_up_to()]).unwrap();
                    emit(Ok(valid))?;
                    let leftover = total - e.valid_up_to();
                    self.pending.copy_within(e.valid_up_to()..total, 0);
                    self.pending_len = leftover;
                    chunk = &chunk[take..];
                }
                Err(e) if e.error_len().is_some() => {
                    let err_len = e.error_len().unwrap();
                    emit(Err(&self.pending[..total]))?;
                    let leftover = total - err_len;
                    self.pending.copy_within(err_len..total, 0);
                    self.pending_len = leftover;
                    chunk = &chunk[take..];
                }
                Err(_) => {
                    self.pending_len = total;
                    return Ok(());
                }
            }
        }

        loop {
            match std::str::from_utf8(chunk) {
                Ok(s) => {
                    if !s.is_empty() {
                        emit(Ok(s))?;
                    }
                    return Ok(());
                }
                Err(e) => {
                    if e.valid_up_to() > 0 {
                        let valid = std::str::from_utf8(&chunk[..e.valid_up_to()]).unwrap();
                        emit(Ok(valid))?;
                    }
                    let rest = &chunk[e.valid_up_to()..];
                    if let Some(err_len) = e.error_len() {
                        emit(Err(rest))?;
                        chunk = &rest[err_len..];
                    } else {
                        self.pending[..rest.len()].copy_from_slice(rest);
                        self.pending_len = rest.len();
                        return Ok(());
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strict_validates_split_multibyte_and_rejects_trailing_incomplete() {
        let mut s = Utf8Stream::default();
        let crab = "🦀".as_bytes();
        s.push_strict(&crab[..2]).unwrap();
        s.push_strict(&crab[2..]).unwrap();
        s.finish_strict().unwrap();

        let mut bad = Utf8Stream::default();
        bad.push_strict(&crab[..2]).unwrap();
        assert!(bad.finish_strict().is_err());

        let mut invalid = Utf8Stream::default();
        invalid.push_strict(&crab[..1]).unwrap();
        assert!(invalid.push_strict(b"a").is_err());
    }

    #[test]
    fn lossy_decodes_split_multibyte_and_replaces_invalid_sequences() {
        let mut s = Utf8Stream::default();
        let mut out = String::new();
        let mut acc = String::new();
        let crab = "🦀".as_bytes();
        s.decode_lossy(&crab[..2], &mut out);
        acc.push_str(&out);
        s.decode_lossy(&crab[2..], &mut out);
        acc.push_str(&out);
        s.decode_lossy(&[0xf0, b'a', 0xff], &mut out);
        acc.push_str(&out);
        s.finish_lossy(&mut out);
        acc.push_str(&out);
        assert_eq!(acc, "🦀\u{FFFD}a\u{FFFD}");

        // Incomplete trailing bytes at EOF emit one replacement character.
        let mut s2 = Utf8Stream::default();
        s2.decode_lossy(&crab[..2], &mut out);
        assert!(out.is_empty());
        s2.finish_lossy(&mut out);
        assert_eq!(out, "\u{FFFD}");
    }
}
