//! Node's `StringBytes` (src/string_bytes.cc, deps/nbytes) over QuickJS:
//! converting between JavaScript strings and bytes in each of Node's
//! encodings, with the same lenient decoding, truncation and replacement
//! rules. Shared by the `buffer`, `string_decoder` and `encoding_binding`
//! bindings.
//!
//! A string is read as its UTF-16 code units, which is what V8 hands Node; a
//! string whose units all fit in a byte is kept as bytes, as V8 keeps a
//! one-byte string.
use std::ptr::NonNull;

use rquickjs::{Ctx, Error, FromJs, Object, Result, Value, qjs};

/// Node's `enum encoding` (src/node.h), by the ids `internalBinding
/// ('string_decoder').encodings` and `encodingsMap` use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Encoding {
    Ascii = 0,
    Utf8 = 1,
    Base64 = 2,
    Ucs2 = 3,
    Latin1 = 4,
    Hex = 5,
    Buffer = 6,
    Base64Url = 7,
}

impl Encoding {
    pub(crate) fn from_id(id: i64) -> Option<Self> {
        Some(match id {
            0 => Self::Ascii,
            1 => Self::Utf8,
            2 => Self::Base64,
            3 => Self::Ucs2,
            4 => Self::Latin1,
            5 => Self::Hex,
            6 => Self::Buffer,
            7 => Self::Base64Url,
            _ => return None,
        })
    }

    /// `ParseEncoding` (src/api/encoding.cc): a case-insensitive name, read
    /// as the C string Node sees, so only up to a NUL.
    pub(crate) fn parse(name: &str, default: Self) -> Self {
        let name = name.split('\0').next().unwrap_or_default();
        let is = |candidate: &str| name.eq_ignore_ascii_case(candidate);
        if is("utf8") || is("utf-8") {
            Self::Utf8
        } else if is("ucs2") || is("ucs-2") || is("utf16le") || is("utf-16le") {
            Self::Ucs2
        } else if is("latin1") || is("binary") {
            Self::Latin1
        } else if is("buffer") {
            Self::Buffer
        } else if is("base64") {
            Self::Base64
        } else if is("base64url") {
            Self::Base64Url
        } else if is("ascii") {
            Self::Ascii
        } else if is("hex") {
            Self::Hex
        } else {
            default
        }
    }
}

/// `Buffer::kMaxLength`: the longest `Uint8Array` the engine makes. QuickJS
/// caps an `ArrayBuffer` at `INT32_MAX` bytes.
pub(crate) const MAX_LENGTH: usize = i32::MAX as usize;

/// `v8::String::kMaxLength`: QuickJS's `JS_STRING_LEN_MAX` (`0x1fffffe8`).
pub(crate) const STRING_MAX_LENGTH: usize = (1 << 29) - 24;

/// An error as Node's C++ `THROW_ERR_*` makes it: a plain `kind` error whose
/// own `code` property names it.
pub(crate) fn throw<'js>(ctx: &Ctx<'js>, kind: &str, code: &str, message: &str) -> Error {
    let made = (|| -> Result<Value<'js>> {
        let constructor: rquickjs::Function = ctx.globals().get(kind)?;
        let error: Object = constructor.call((message,))?;
        error.set("code", code)?;
        Ok(error.into_value())
    })();
    match made {
        Ok(error) => ctx.throw(error),
        Err(error) => error,
    }
}

/// `ERR_STRING_TOO_LONG`.
pub(crate) fn string_too_long(ctx: &Ctx<'_>) -> Error {
    throw(
        ctx,
        "Error",
        "ERR_STRING_TOO_LONG",
        &format!("Cannot create a string longer than 0x{STRING_MAX_LENGTH:x} characters"),
    )
}

/// The bytes behind an `ArrayBufferView`, `ArrayBuffer` or
/// `SharedArrayBuffer`. They alias engine memory: valid only until
/// JavaScript runs again, so take them after every argument has been
/// coerced. A detached buffer has no bytes, as in V8.
#[derive(Clone, Copy)]
pub(crate) struct Bytes {
    ptr: NonNull<u8>,
    len: usize,
    immutable: bool,
}

impl Bytes {
    const EMPTY: Self = Self {
        ptr: NonNull::dangling(),
        len: 0,
        immutable: false,
    };

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// Backed by an immutable `ArrayBuffer` (`transferToImmutable`).
    pub(crate) fn immutable(&self) -> bool {
        self.immutable
    }

    /// # Safety
    /// No JavaScript may run while the slice is alive.
    pub(crate) unsafe fn slice<'a>(&self) -> &'a [u8] {
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }

    /// # Safety
    /// No JavaScript may run while the slice is alive, and no other slice of
    /// the same memory may be.
    #[allow(clippy::mut_from_ref)]
    pub(crate) unsafe fn slice_mut<'a>(&self) -> &'a mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
    }

    pub(crate) fn ptr(&self) -> *mut u8 {
        self.ptr.as_ptr()
    }
}

/// `value->IsArrayBufferView()`: a typed array or a `DataView`.
pub(crate) fn is_view(value: &Value<'_>) -> bool {
    let raw = value.as_raw();
    unsafe { qjs::JS_GetTypedArrayType(raw) >= 0 || qjs::JS_IsDataView(raw) }
}

/// The bytes of an `ArrayBuffer` or `SharedArrayBuffer`; `None` for
/// anything else.
pub(crate) fn buffer_bytes<'js>(ctx: &Ctx<'js>, value: &Value<'js>) -> Option<Bytes> {
    let object = value.as_object()?;
    if !is_any_array_buffer(object) {
        return None;
    }
    let mut size: qjs::size_t = 0;
    let data = unsafe { qjs::JS_GetArrayBuffer(ctx.as_raw().as_ptr(), &mut size, value.as_raw()) };
    let immutable = unsafe { qjs::JS_IsImmutableArrayBuffer(value.as_raw()) } > 0;
    match NonNull::new(data) {
        Some(ptr) => Some(Bytes {
            ptr,
            len: size as usize,
            immutable,
        }),
        None => {
            // Empty, or detached: QuickJS throws for that, V8 reports no
            // bytes.
            let _ = ctx.catch();
            Some(Bytes {
                immutable,
                ..Bytes::EMPTY
            })
        }
    }
}

fn is_any_array_buffer(object: &Object<'_>) -> bool {
    let raw = object.as_raw();
    unsafe { qjs::JS_IsArrayBuffer(raw) || is_shared_array_buffer(raw) }
}

/// QuickJS has no `JS_IsSharedArrayBuffer`. Its class follows
/// `JS_CLASS_ARRAY_BUFFER` (quickjs.c's class enum), whose id
/// `JS_IsArrayBuffer` reveals on any `ArrayBuffer`.
unsafe fn is_shared_array_buffer(raw: qjs::JSValue) -> bool {
    let array_buffer = ARRAY_BUFFER_CLASS.load(std::sync::atomic::Ordering::Relaxed);
    array_buffer != 0
        && unsafe { qjs::JS_IsObject(raw) && qjs::JS_GetClassID(raw) == array_buffer + 1 }
}

static ARRAY_BUFFER_CLASS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Learn `JS_CLASS_ARRAY_BUFFER` from an `ArrayBuffer`: a build constant.
pub(crate) fn learn_classes(ctx: &Ctx<'_>) -> Result<()> {
    let probe = rquickjs::ArrayBuffer::new(ctx.clone(), Vec::<u8>::new())?;
    let class = unsafe { qjs::JS_GetClassID(probe.as_value().as_raw()) };
    ARRAY_BUFFER_CLASS.store(class, std::sync::atomic::Ordering::Relaxed);
    Ok(())
}

/// The bytes a view covers; `None` when `value` is not an
/// `ArrayBufferView` (nor, when `buffers`, an `ArrayBuffer`).
pub(crate) fn bytes<'js>(ctx: &Ctx<'js>, value: &Value<'js>, buffers: bool) -> Option<Bytes> {
    let raw = value.as_raw();
    let context = ctx.as_raw().as_ptr();
    if unsafe { qjs::JS_GetTypedArrayType(raw) } >= 0 {
        let mut offset: qjs::size_t = 0;
        let mut length: qjs::size_t = 0;
        let buffer = unsafe {
            qjs::JS_GetTypedArrayBuffer(
                context,
                raw,
                &mut offset,
                &mut length,
                std::ptr::null_mut(),
            )
        };
        if unsafe { qjs::JS_IsException(buffer) } {
            // Detached or out of bounds.
            let _ = ctx.catch();
            return Some(Bytes::EMPTY);
        }
        let buffer = unsafe { Value::from_raw(ctx.clone(), buffer) };
        return within(ctx, &buffer, offset as usize, length as usize);
    }
    if unsafe { qjs::JS_IsDataView(raw) } {
        let view = value.as_object()?;
        let range = (|| -> Result<(Value<'js>, usize, usize)> {
            let buffer: Value = view.get("buffer")?;
            let offset: f64 = view.get("byteOffset")?;
            let length: f64 = view.get("byteLength")?;
            Ok((buffer, offset as usize, length as usize))
        })();
        let Ok((buffer, offset, length)) = range else {
            let _ = ctx.catch();
            return Some(Bytes::EMPTY);
        };
        return within(ctx, &buffer, offset, length);
    }
    if buffers {
        return buffer_bytes(ctx, value);
    }
    None
}

/// `length` bytes at `offset` into `buffer`.
fn within<'js>(ctx: &Ctx<'js>, buffer: &Value<'js>, offset: usize, length: usize) -> Option<Bytes> {
    let whole = buffer_bytes(ctx, buffer)?;
    if length == 0 || offset + length > whole.len {
        return Some(Bytes {
            immutable: whole.immutable,
            ..Bytes::EMPTY
        });
    }
    let ptr = unsafe { NonNull::new_unchecked(whole.ptr().add(offset)) };
    Some(Bytes {
        ptr,
        len: length,
        immutable: whole.immutable,
    })
}

/// A string's contents: one byte per unit when every unit fits, as V8
/// stores a one-byte string, otherwise UTF-16.
pub(crate) enum Text {
    Latin1(Vec<u8>),
    Utf16(Vec<u16>),
}

/// A string's units as the engine stores them, borrowed.
enum Units<'a> {
    Latin1(&'a [u8]),
    Utf16(&'a [u16]),
}

/// Calls `f` with the units of `value` (converted with `ToString` when it is
/// not a string) without copying them onto the guest heap.
fn with_units<'js, T>(
    ctx: &Ctx<'js>,
    value: &Value<'js>,
    f: impl FnOnce(Units<'_>) -> T,
) -> Result<T> {
    let context = ctx.as_raw().as_ptr();
    let mut data: *const std::ffi::c_void = std::ptr::null();
    let mut len: qjs::size_t = 0;
    let mut wide = false;
    unsafe {
        let string =
            qjs::JS_bruh_StringView(context, value.as_raw(), &mut data, &mut len, &mut wide);
        if qjs::JS_IsException(string) {
            return Err(Error::Exception);
        }
        let len = len as usize;
        let units = if len == 0 {
            Units::Latin1(&[])
        } else if wide {
            Units::Utf16(std::slice::from_raw_parts(data as *const u16, len))
        } else {
            Units::Latin1(std::slice::from_raw_parts(data as *const u8, len))
        };
        let result = f(units);
        qjs::JS_FreeValue(context, string);
        Ok(result)
    }
}

fn latin1_utf8_len(bytes: &[u8]) -> usize {
    bytes.len() + bytes.iter().filter(|&&b| b >= 0x80).count()
}

const fn is_high(unit: u16) -> bool {
    unit & 0xFC00 == 0xD800
}

const fn is_low(unit: u16) -> bool {
    unit & 0xFC00 == 0xDC00
}

impl Text {
    /// The units of `value`, converted with `ToString` first when it is not
    /// a string.
    pub(crate) fn read<'js>(ctx: &Ctx<'js>, value: &Value<'js>) -> Result<Self> {
        let string = if value.is_string() {
            value.clone()
        } else {
            rquickjs::convert::Coerced::<rquickjs::String>::from_js(ctx, value.clone())?
                .0
                .into_value()
        };
        with_units(ctx, &string, |units| match units {
            Units::Latin1(bytes) => Self::Latin1(bytes.to_vec()),
            Units::Utf16(units) if units.iter().all(|&unit| unit <= 0xFF) => {
                Self::Latin1(units.iter().map(|&unit| unit as u8).collect())
            }
            Units::Utf16(units) => Self::Utf16(units.to_vec()),
        })
    }

    /// UTF-8 length of `value` (a string) with each lone surrogate as
    /// U+FFFD, read in place: `Buffer.byteLength` of a string near the heap
    /// limit must not need a copy of it.
    pub(crate) fn utf8_len_of<'js>(ctx: &Ctx<'js>, value: &Value<'js>) -> Result<usize> {
        with_units(ctx, value, |units| match units {
            Units::Latin1(bytes) => latin1_utf8_len(bytes),
            Units::Utf16(units) => utf16_utf8_len(units),
        })
    }

    /// Length in UTF-16 units.
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Latin1(bytes) => bytes.len(),
            Self::Utf16(units) => units.len(),
        }
    }

    pub(crate) fn is_latin1(&self) -> bool {
        matches!(self, Self::Latin1(_))
    }

    /// Each unit truncated to its low byte, as nbytes reads a two-byte
    /// string for hex and base64.
    fn low_bytes(&self) -> std::borrow::Cow<'_, [u8]> {
        match self {
            Self::Latin1(bytes) => bytes.into(),
            Self::Utf16(units) => units
                .iter()
                .map(|&unit| unit as u8)
                .collect::<Vec<_>>()
                .into(),
        }
    }

    /// UTF-8 length with each lone surrogate as U+FFFD (`Utf8LengthV2`).
    pub(crate) fn utf8_len(&self) -> usize {
        match self {
            Self::Latin1(bytes) => latin1_utf8_len(bytes),
            Self::Utf16(units) => utf16_utf8_len(units),
        }
    }

    /// `WriteUtf8V2` with `kReplaceInvalidUtf8`: whole characters only, a
    /// lone surrogate as U+FFFD. Returns (bytes written, units read).
    pub(crate) fn write_utf8(&self, dst: &mut [u8]) -> (usize, usize) {
        match self {
            Self::Latin1(bytes) => {
                let mut written = 0;
                let mut read = 0;
                for &byte in bytes {
                    if byte < 0x80 {
                        if written == dst.len() {
                            break;
                        }
                        dst[written] = byte;
                        written += 1;
                    } else {
                        if written + 2 > dst.len() {
                            break;
                        }
                        dst[written] = 0xC0 | (byte >> 6);
                        dst[written + 1] = 0x80 | (byte & 0x3F);
                        written += 2;
                    }
                    read += 1;
                }
                (written, read)
            }
            Self::Utf16(units) => write_utf16_as_utf8(units, dst),
        }
    }

    /// `StringBytes::Write`: bytes written into `dst`.
    pub(crate) fn write(&self, dst: &mut [u8], encoding: Encoding) -> usize {
        let dst_len = dst.len().min(i32::MAX as usize);
        let dst = &mut dst[..dst_len];
        match encoding {
            Encoding::Ascii | Encoding::Latin1 => {
                let n = dst.len().min(self.len());
                match self {
                    Self::Latin1(bytes) => dst[..n].copy_from_slice(&bytes[..n]),
                    Self::Utf16(units) => {
                        for (out, &unit) in dst[..n].iter_mut().zip(units) {
                            *out = unit as u8;
                        }
                    }
                }
                n
            }
            Encoding::Buffer | Encoding::Utf8 => self.write_utf8(dst).0,
            Encoding::Ucs2 => {
                let n = (dst.len() / 2).min(self.len());
                for i in 0..n {
                    let unit = match self {
                        Self::Latin1(bytes) => bytes[i] as u16,
                        Self::Utf16(units) => units[i],
                    };
                    dst[2 * i..2 * i + 2].copy_from_slice(&unit.to_le_bytes());
                }
                n * 2
            }
            Encoding::Base64 | Encoding::Base64Url => base64_decode(dst, &self.low_bytes()),
            Encoding::Hex => hex_decode(dst, &self.low_bytes()),
        }
    }

    /// `StringBytes::Size`.
    pub(crate) fn size(&self, encoding: Encoding) -> usize {
        match encoding {
            Encoding::Ascii | Encoding::Latin1 => self.len(),
            Encoding::Buffer | Encoding::Utf8 => self.utf8_len(),
            Encoding::Ucs2 => self.len() * 2,
            Encoding::Base64 => self.len().div_ceil(3) * 4,
            Encoding::Base64Url => (self.len() * 4).div_ceil(3),
            Encoding::Hex => self.len() / 2,
        }
    }

    /// The units, widened when one-byte.
    pub(crate) fn units(&self) -> std::borrow::Cow<'_, [u16]> {
        match self {
            Self::Latin1(bytes) => bytes.iter().map(|&b| b as u16).collect::<Vec<_>>().into(),
            Self::Utf16(units) => units.into(),
        }
    }
}

fn utf16_utf8_len(units: &[u16]) -> usize {
    let mut len = 0;
    let mut i = 0;
    while i < units.len() {
        let unit = units[i];
        len += if unit < 0x80 {
            1
        } else if unit < 0x800 {
            2
        } else if is_high(unit) && i + 1 < units.len() && is_low(units[i + 1]) {
            i += 1;
            4
        } else {
            3
        };
        i += 1;
    }
    len
}

/// The code point at `units[i]` and how many units it takes, a lone
/// surrogate read as U+FFFD.
fn code_point(units: &[u16], i: usize) -> (u32, usize) {
    let unit = units[i];
    if is_high(unit) && i + 1 < units.len() && is_low(units[i + 1]) {
        let point = 0x10000 + (((unit as u32) & 0x3FF) << 10) + ((units[i + 1] as u32) & 0x3FF);
        (point, 2)
    } else if unit & 0xF800 == 0xD800 {
        (0xFFFD, 1)
    } else {
        (unit as u32, 1)
    }
}

fn write_utf16_as_utf8(units: &[u16], dst: &mut [u8]) -> (usize, usize) {
    let mut written = 0;
    let mut read = 0;
    while read < units.len() {
        let (point, taken) = code_point(units, read);
        let ch = char::from_u32(point).unwrap_or('\u{FFFD}');
        let width = ch.len_utf8();
        if written + width > dst.len() {
            break;
        }
        ch.encode_utf8(&mut dst[written..]);
        written += width;
        read += taken;
    }
    (written, read)
}

/// The well-formed copy of `units` (`to_well_formed_utf16`).
pub(crate) fn well_formed(units: &[u16]) -> Vec<u16> {
    let mut out = units.to_vec();
    let mut i = 0;
    while i < out.len() {
        let (_, taken) = code_point(units, i);
        if taken == 1 && units[i] & 0xF800 == 0xD800 {
            out[i] = 0xFFFD;
        }
        i += taken;
    }
    out
}

/// nbytes' `unbase64_table`: both alphabets; anything else is >= 64.
const UNBASE64: [u8; 256] = {
    let mut table = [255u8; 256];
    let mut i = 0;
    while i < 26 {
        table[b'A' as usize + i] = i as u8;
        table[b'a' as usize + i] = 26 + i as u8;
        i += 1;
    }
    let mut d = 0;
    while d < 10 {
        table[b'0' as usize + d] = 52 + d as u8;
        d += 1;
    }
    table[b'+' as usize] = 62;
    table[b'-' as usize] = 62;
    table[b'/' as usize] = 63;
    table[b'_' as usize] = 63;
    table
};

fn base64_decoded_size_fast(size: usize) -> usize {
    if size > 1 {
        (size / 4) * 3 + (size % 4).div_ceil(2)
    } else {
        0
    }
}

/// nbytes' `Base64DecodeGroupSlow`: one group of four legal characters,
/// skipping anything else; false stops decoding.
fn base64_group_slow(dst: &mut [u8], src: &[u8], i: &mut usize, k: &mut usize) -> bool {
    let mut hi = 0u8;
    for step in 0..4 {
        let lo = loop {
            let c = src[*i];
            let lo = UNBASE64[c as usize];
            *i += 1;
            if lo < 64 {
                break lo;
            }
            if c == b'=' || *i >= src.len() {
                return false;
            }
        };
        match step {
            1 => {
                dst[*k] = ((hi & 0x3F) << 2) | ((lo & 0x30) >> 4);
                *k += 1;
            }
            2 => {
                dst[*k] = ((hi & 0x0F) << 4) | ((lo & 0x3C) >> 2);
                *k += 1;
            }
            3 => {
                dst[*k] = ((hi & 0x03) << 6) | (lo & 0x3F);
                *k += 1;
            }
            _ => {}
        }
        if *i >= src.len() || *k >= dst.len() {
            return false;
        }
        hi = lo;
    }
    true
}

/// nbytes' `Base64Decode`: Node's lenient decoder for `base64` and
/// `base64url` alike. Bytes written.
pub(crate) fn base64_decode(dst: &mut [u8], src: &[u8]) -> usize {
    let decoded_size = if src.len() < 2 {
        0
    } else {
        let mut size = src.len();
        if src[size - 1] == b'=' {
            size -= 1;
            if src[size - 1] == b'=' {
                size -= 1;
            }
        }
        base64_decoded_size_fast(size)
    };
    let available = dst.len().min(decoded_size);
    let max_k = available / 3 * 3;
    let mut max_i = src.len() / 4 * 4;
    let mut i = 0;
    let mut k = 0;
    while i < max_i && k < max_k {
        let txt = [
            UNBASE64[src[i] as usize],
            UNBASE64[src[i + 1] as usize],
            UNBASE64[src[i + 2] as usize],
            UNBASE64[src[i + 3] as usize],
        ];
        let v = u32::from_be_bytes(txt);
        if v & 0x8080_8080 != 0 {
            if !base64_group_slow(dst, src, &mut i, &mut k) {
                return k;
            }
            max_i = i + (src.len() - i) / 4 * 4;
        } else {
            dst[k] = (((v >> 22) & 0xFC) | ((v >> 20) & 0x03)) as u8;
            dst[k + 1] = (((v >> 12) & 0xF0) | ((v >> 10) & 0x0F)) as u8;
            dst[k + 2] = (((v >> 2) & 0xC0) | (v & 0x3F)) as u8;
            i += 4;
            k += 3;
        }
    }
    if i < src.len() && k < dst.len() {
        base64_group_slow(dst, src, &mut i, &mut k);
    }
    k
}

const fn unhex(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

/// nbytes' `HexDecode`: pairs until the first that is not hex.
pub(crate) fn hex_decode(dst: &mut [u8], src: &[u8]) -> usize {
    let mut i = 0;
    while i < dst.len() && i * 2 + 1 < src.len() {
        let (Some(a), Some(b)) = (unhex(src[i * 2]), unhex(src[i * 2 + 1])) else {
            return i;
        };
        dst[i] = (a << 4) | b;
        i += 1;
    }
    i
}

const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const BASE64URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// simdutf's `binary_to_base64`: padded for `base64`, unpadded for
/// `base64url`.
pub(crate) fn base64_encode(src: &[u8], url: bool) -> Vec<u8> {
    let alphabet = if url { BASE64URL } else { BASE64 };
    let mut out = Vec::with_capacity(src.len().div_ceil(3) * 4);
    let (chunks, remainder) = src.as_chunks::<3>();
    for chunk in chunks {
        let n = (chunk[0] as u32) << 16 | (chunk[1] as u32) << 8 | chunk[2] as u32;
        out.extend([18, 12, 6, 0].map(|shift| alphabet[(n >> shift) as usize & 63]));
    }
    match *remainder {
        [a] => {
            out.push(alphabet[(a >> 2) as usize]);
            out.push(alphabet[((a & 3) << 4) as usize]);
            if !url {
                out.extend(b"==");
            }
        }
        [a, b] => {
            out.push(alphabet[(a >> 2) as usize]);
            out.push(alphabet[(((a & 3) << 4) | (b >> 4)) as usize]);
            out.push(alphabet[((b & 15) << 2) as usize]);
            if !url {
                out.push(b'=');
            }
        }
        _ => {}
    }
    out
}

/// simdutf's `base64_to_binary` with default options, the WHATWG
/// forgiving-base64 decode `atob` uses. `Err(-1)` when one character is left
/// over, `Err(-2)` for an invalid character.
pub(crate) fn forgiving_base64_decode(src: &[u8]) -> std::result::Result<Vec<u8>, i32> {
    let mut data = Vec::with_capacity(src.len());
    let mut padding = 0;
    for &c in src {
        match c {
            b' ' | b'\t' | b'\n' | b'\x0C' | b'\r' => {}
            b'=' => padding += 1,
            _ => {
                let value = BASE64.iter().position(|&a| a == c).ok_or(-2)?;
                if padding > 0 {
                    return Err(-2);
                }
                data.push(value as u8);
            }
        }
    }
    if padding > 2 {
        return Err(-2);
    }
    if data.len() % 4 == 1 {
        return Err(-1);
    }
    if padding > 0 && (data.len() + padding) % 4 != 0 {
        return Err(-2);
    }
    let mut out = Vec::with_capacity(data.len() / 4 * 3 + 2);
    for group in data.chunks(4) {
        let n = group
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, &v)| n | (v as u32) << (18 - 6 * i));
        let bytes = n.to_be_bytes();
        out.extend_from_slice(&bytes[1..group.len()]);
    }
    Ok(out)
}

/// A JavaScript string from valid UTF-8.
pub(crate) fn string_from_str<'js>(ctx: &Ctx<'js>, s: &str) -> Result<Value<'js>> {
    Ok(rquickjs::String::from_str(ctx.clone(), s)?.into_value())
}

/// A JavaScript string from UTF-16 units, lone surrogates kept.
pub(crate) fn string_from_utf16<'js>(ctx: &Ctx<'js>, units: &[u16]) -> Result<Value<'js>> {
    if units.len() > STRING_MAX_LENGTH {
        return Err(string_too_long(ctx));
    }
    if units.iter().all(|&unit| unit < 0x80) {
        let ascii: Vec<u8> = units.iter().map(|&unit| unit as u8).collect();
        return string_from_str(ctx, std::str::from_utf8(&ascii).expect("ASCII"));
    }
    unsafe {
        let value = qjs::JS_NewStringUTF16(ctx.as_raw().as_ptr(), units.as_ptr(), units.len() as _);
        if qjs::JS_IsException(value) {
            return Err(Error::Exception);
        }
        Ok(Value::from_raw(ctx.clone(), value))
    }
}

/// A JavaScript string with one unit per byte.
pub(crate) fn string_from_latin1<'js>(ctx: &Ctx<'js>, bytes: &[u8]) -> Result<Value<'js>> {
    if bytes.len() > STRING_MAX_LENGTH {
        return Err(string_too_long(ctx));
    }
    if bytes.is_ascii() {
        return string_from_str(ctx, std::str::from_utf8(bytes).expect("ASCII"));
    }
    let s: String = bytes.iter().map(|&b| b as char).collect();
    string_from_str(ctx, &s)
}

/// UTF-8 decoded as V8's `String::NewFromUtf8` does: each maximal invalid
/// subpart becomes one U+FFFD.
pub(crate) fn string_from_utf8<'js>(ctx: &Ctx<'js>, bytes: &[u8]) -> Result<Value<'js>> {
    if bytes.len() > STRING_MAX_LENGTH && utf8_utf16_len(bytes) > STRING_MAX_LENGTH {
        return Err(string_too_long(ctx));
    }
    match std::str::from_utf8(bytes) {
        Ok(s) => string_from_str(ctx, s),
        Err(_) => string_from_str(ctx, &String::from_utf8_lossy(bytes)),
    }
}

/// UTF-16 length of `bytes` decoded with replacement.
pub(crate) fn utf8_utf16_len(bytes: &[u8]) -> usize {
    if bytes.is_ascii() {
        return bytes.len();
    }
    bytes
        .utf8_chunks()
        .map(|chunk| {
            chunk.valid().chars().map(char::len_utf16).sum::<usize>()
                + usize::from(!chunk.invalid().is_empty())
        })
        .sum()
}

/// `StringBytes::Encode` for the string encodings.
pub(crate) fn encode<'js>(ctx: &Ctx<'js>, bytes: &[u8], encoding: Encoding) -> Result<Value<'js>> {
    if bytes.len() > MAX_LENGTH {
        return Err(throw(
            ctx,
            "Error",
            "ERR_BUFFER_TOO_LARGE",
            &format!("Cannot create a Buffer larger than 0x{MAX_LENGTH:x} bytes"),
        ));
    }
    match encoding {
        Encoding::Ascii => {
            if bytes.is_ascii() {
                string_from_latin1(ctx, bytes)
            } else {
                let ascii: Vec<u8> = bytes.iter().map(|&b| b & 0x7F).collect();
                string_from_latin1(ctx, &ascii)
            }
        }
        Encoding::Utf8 | Encoding::Buffer => string_from_utf8(ctx, bytes),
        Encoding::Latin1 => string_from_latin1(ctx, bytes),
        Encoding::Base64 | Encoding::Base64Url => {
            let encoded = base64_encode(bytes, encoding == Encoding::Base64Url);
            string_from_latin1(ctx, &encoded)
        }
        Encoding::Hex => {
            const DIGITS: &[u8; 16] = b"0123456789abcdef";
            let mut hex = Vec::with_capacity(bytes.len() * 2);
            for &b in bytes {
                hex.push(DIGITS[(b >> 4) as usize]);
                hex.push(DIGITS[(b & 15) as usize]);
            }
            string_from_latin1(ctx, &hex)
        }
        Encoding::Ucs2 => {
            let units: Vec<u16> = bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&pair| u16::from_le_bytes(pair))
                .collect();
            string_from_utf16(ctx, &units)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lenient_base64_matches_nbytes() {
        let decode = |s: &str| {
            let mut out = vec![0; s.len()];
            let n = base64_decode(&mut out, s.as_bytes());
            out.truncate(n);
            out
        };
        assert_eq!(decode("aGVsbG8="), b"hello");
        assert_eq!(decode("aGVs bG8"), b"hello");
        assert_eq!(decode("QQ==QQ=="), b"A");
        assert_eq!(decode("_-8"), [0xFF, 0xEF]);
        assert_eq!(decode("Q"), b"");
    }

    #[test]
    fn forgiving_base64_reports_simdutf_errors() {
        assert_eq!(forgiving_base64_decode(b"ab=="), Ok(b"i".to_vec()));
        assert_eq!(forgiving_base64_decode(b"a"), Err(-1));
        assert_eq!(forgiving_base64_decode(b"abcde=="), Err(-1));
        assert_eq!(forgiving_base64_decode(b"a==="), Err(-2));
        assert_eq!(forgiving_base64_decode(b"abcd="), Err(-2));
        assert_eq!(forgiving_base64_decode(b"YR=="), Ok(b"a".to_vec()));
        assert_eq!(
            forgiving_base64_decode(b"abcdefg="),
            Ok(b"i\xb7\x1dy\xf8".to_vec())
        );
    }

    #[test]
    fn hex_stops_at_the_first_bad_pair() {
        let mut out = [0; 4];
        assert_eq!(hex_decode(&mut out, b"abzz"), 1);
        assert_eq!(hex_decode(&mut out, b"abc"), 1);
    }
}
