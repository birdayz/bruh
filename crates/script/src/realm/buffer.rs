//! The natives behind `internalBinding('buffer')`: a port of
//! src/node_buffer.cc. `bindings/buffer.js` adds what needs no bytes.
//!
//! Each function reads its arguments the way the C++ does (`ParseArrayIndex`,
//! `IntegerValue`, `Uint32Value`), which can run JavaScript, and only then
//! takes the bytes it works on: a pointer into a typed array is valid only
//! until JavaScript runs again.
use rquickjs::function::Rest;
use rquickjs::{Ctx, FromJs, Function, Object, Result, Value};

use super::string_bytes::{self, Bytes, Encoding, Text, throw};

type Args<'js> = Rest<Value<'js>>;

pub(crate) fn arg<'js>(ctx: &Ctx<'js>, args: &Args<'js>, index: usize) -> Value<'js> {
    args.0
        .get(index)
        .cloned()
        .unwrap_or_else(|| Value::new_undefined(ctx.clone()))
}

/// `value.As<Number>()->Value()` for an argument JavaScript has already
/// validated as a number.
fn number(value: &Value<'_>) -> f64 {
    value.as_number().unwrap_or(0.0)
}

/// `value.As<Integer>()->Value()`.
fn integer(value: &Value<'_>) -> i64 {
    number(value) as i64
}

/// `ParseArrayIndex`: `None` is out of bounds.
fn array_index<'js>(ctx: &Ctx<'js>, value: &Value<'js>, default: usize) -> Result<Option<usize>> {
    if value.is_undefined() {
        return Ok(Some(default));
    }
    let n = rquickjs::convert::Coerced::<f64>::from_js(ctx, value.clone())?.0;
    let n = n as i64;
    Ok(usize::try_from(n).ok())
}

fn out_of_range(ctx: &Ctx<'_>) -> rquickjs::Error {
    throw(ctx, "RangeError", "ERR_OUT_OF_RANGE", "Index out of range")
}

/// `THROW_AND_RETURN_IF_OOB(ParseArrayIndex(...))`.
fn index<'js>(ctx: &Ctx<'js>, value: &Value<'js>, default: usize) -> Result<usize> {
    array_index(ctx, value, default)?.ok_or_else(|| out_of_range(ctx))
}

/// `THROW_AND_RETURN_UNLESS_BUFFER`: the bytes of an `ArrayBufferView`.
pub(crate) fn view<'js>(ctx: &Ctx<'js>, value: &Value<'js>) -> Result<Bytes> {
    string_bytes::bytes(ctx, value, false).ok_or_else(|| {
        throw(
            ctx,
            "TypeError",
            "ERR_INVALID_ARG_TYPE",
            "argument must be a buffer",
        )
    })
}

/// The bytes of a typed array, `ArrayBuffer` or `SharedArrayBuffer`.
fn contents<'js>(ctx: &Ctx<'js>, value: &Value<'js>) -> Result<Bytes> {
    string_bytes::bytes(ctx, value, true).ok_or_else(|| {
        throw(
            ctx,
            "TypeError",
            "ERR_INVALID_ARG_TYPE",
            "argument must be a buffer",
        )
    })
}

fn string_arg<'js>(ctx: &Ctx<'js>, value: &Value<'js>) -> Result<Text> {
    if !value.is_string() {
        return Err(throw(
            ctx,
            "TypeError",
            "ERR_INVALID_ARG_TYPE",
            "argument must be a string",
        ));
    }
    Text::read(ctx, value)
}

/// `StringSlice<encoding>(buffer, start, end)`.
fn slice<'js>(ctx: Ctx<'js>, args: Args<'js>, encoding: Encoding) -> Result<Value<'js>> {
    let buffer = arg(&ctx, &args, 0);
    let length = view(&ctx, &buffer)?.len();
    let empty = || string_bytes::string_from_str(&ctx, "");
    if length == 0 {
        return empty();
    }
    let start = index(&ctx, &arg(&ctx, &args, 1), 0)?;
    let end = index(&ctx, &arg(&ctx, &args, 2), length)?;
    if end <= start {
        return empty();
    }
    let bytes = view(&ctx, &buffer)?;
    if end > length || end > bytes.len() {
        return Err(out_of_range(&ctx));
    }
    let data = unsafe { &bytes.slice()[start..end] };
    string_bytes::encode(&ctx, data, encoding)
}

/// `StringWrite<encoding>` and `SlowWriteString<encoding>`:
/// `(buffer, string, offset, maxLength)`, bytes written.
fn write<'js>(ctx: Ctx<'js>, args: Args<'js>, encoding: Encoding) -> Result<usize> {
    let buffer = arg(&ctx, &args, 0);
    let length = view(&ctx, &buffer)?.len();
    let text = string_arg(&ctx, &arg(&ctx, &args, 1))?;
    let offset = index(&ctx, &arg(&ctx, &args, 2), 0)?;
    if offset > length {
        return Err(throw(
            &ctx,
            "RangeError",
            "ERR_BUFFER_OUT_OF_BOUNDS",
            "\"offset\" is outside of buffer bounds",
        ));
    }
    let max_length = index(&ctx, &arg(&ctx, &args, 3), length - offset)?.min(length - offset);
    if max_length == 0 {
        return Ok(0);
    }
    let bytes = view(&ctx, &buffer)?;
    if bytes.immutable() || offset >= bytes.len() {
        return Ok(0);
    }
    let end = (offset + max_length).min(bytes.len());
    let dst = unsafe { &mut bytes.slice_mut()[offset..end] };
    Ok(text.write(dst, encoding))
}

/// `byteLengthUtf8(string)`.
fn byte_length_utf8<'js>(ctx: Ctx<'js>, string: Value<'js>) -> Result<usize> {
    Ok(Text::read(&ctx, &string)?.utf8_len())
}

/// `copy(source, target, targetStart, sourceStart, nb)`: bytes copied,
/// clamped to both views as `CopyArrayBufferBytes` clamps; none into an
/// immutable buffer.
fn copy<'js>(ctx: Ctx<'js>, args: Args<'js>) -> Result<f64> {
    let target_start = number(&arg(&ctx, &args, 2)) as usize;
    let source_start = number(&arg(&ctx, &args, 3)) as usize;
    let to_copy = number(&arg(&ctx, &args, 4)) as usize;
    let source = view(&ctx, &arg(&ctx, &args, 0))?;
    let target = view(&ctx, &arg(&ctx, &args, 1))?;
    if target.immutable() {
        return Ok(0.0);
    }
    let n = to_copy
        .min(source.len().saturating_sub(source_start))
        .min(target.len().saturating_sub(target_start));
    if n > 0 {
        unsafe {
            std::ptr::copy(
                source.ptr().add(source_start),
                target.ptr().add(target_start),
                n,
            )
        };
    }
    Ok(n as f64)
}

/// `normalizeCompareVal`.
fn normalize(ordering: std::cmp::Ordering, a: usize, b: usize) -> i32 {
    match ordering.then(a.cmp(&b)) {
        std::cmp::Ordering::Less => -1,
        std::cmp::Ordering::Equal => 0,
        std::cmp::Ordering::Greater => 1,
    }
}

/// `compare(a, b)`.
fn compare<'js>(ctx: Ctx<'js>, a: Value<'js>, b: Value<'js>) -> Result<i32> {
    let a = view(&ctx, &a)?;
    let b = view(&ctx, &b)?;
    let (a, b) = unsafe { (a.slice(), b.slice()) };
    let n = a.len().min(b.len());
    Ok(normalize(a[..n].cmp(&b[..n]), a.len(), b.len()))
}

/// `compareOffset(source, target, targetStart, sourceStart, targetEnd,
/// sourceEnd)`.
fn compare_offset<'js>(ctx: Ctx<'js>, args: Args<'js>) -> Result<i32> {
    let source_value = arg(&ctx, &args, 0);
    let target_value = arg(&ctx, &args, 1);
    let source_length = view(&ctx, &source_value)?.len();
    let target_length = view(&ctx, &target_value)?.len();
    let target_start = index(&ctx, &arg(&ctx, &args, 2), 0)?;
    let source_start = index(&ctx, &arg(&ctx, &args, 3), 0)?;
    let target_end = index(&ctx, &arg(&ctx, &args, 4), target_length)?;
    let source_end = index(&ctx, &arg(&ctx, &args, 5), source_length)?;
    if source_start > source_length {
        return Err(throw(
            &ctx,
            "RangeError",
            "ERR_OUT_OF_RANGE",
            "The value of \"sourceStart\" is out of range.",
        ));
    }
    if target_start > target_length {
        return Err(throw(
            &ctx,
            "RangeError",
            "ERR_OUT_OF_RANGE",
            "The value of \"targetStart\" is out of range.",
        ));
    }
    let source_span = source_end.saturating_sub(source_start);
    let target_span = target_end.saturating_sub(target_start);
    let source = unsafe { view(&ctx, &source_value)?.slice() };
    let target = unsafe { view(&ctx, &target_value)?.slice() };
    let to_compare = source_span
        .min(target_span)
        .min(source.len().saturating_sub(source_start))
        .min(target.len().saturating_sub(target_start));
    let ordering = source[source_start..source_start + to_compare]
        .cmp(&target[target_start..target_start + to_compare]);
    Ok(normalize(ordering, source_span, target_span))
}

/// `fill(buffer, value, start, end, encoding)`: undefined when done, -1 for
/// a value that writes no bytes, -2 out of bounds.
fn fill<'js>(ctx: Ctx<'js>, args: Args<'js>) -> Result<Value<'js>> {
    let buffer = arg(&ctx, &args, 0);
    let length = view(&ctx, &buffer)?.len();
    let start = index(&ctx, &arg(&ctx, &args, 2), 0)?;
    let end = index(&ctx, &arg(&ctx, &args, 3), 0)?;
    let undefined = Value::new_undefined(ctx.clone());
    let code = |n: i32| Value::new_int(ctx.clone(), n);
    if start > end || end > length {
        return Ok(code(-2));
    }
    let fill_length = end - start;
    let value = arg(&ctx, &args, 1);
    // The bytes the fill repeats, and how many of them were written.
    let pattern_length;
    if let Some(pattern) = string_bytes::bytes(&ctx, &value, false) {
        let bytes = view(&ctx, &buffer)?;
        if bytes.immutable() || end > bytes.len() {
            return Ok(undefined);
        }
        pattern_length = pattern.len();
        let n = pattern_length.min(fill_length);
        unsafe { std::ptr::copy(pattern.ptr(), bytes.ptr().add(start), n) };
    } else if !value.is_string() {
        // Uint32Value: ToNumber, then modulo 2^32.
        let n = rquickjs::convert::Coerced::<f64>::from_js(&ctx, value)?.0;
        let byte = if n.is_finite() {
            n.trunc().rem_euclid(4294967296.0) as u32 as u8
        } else {
            0
        };
        let bytes = view(&ctx, &buffer)?;
        if !bytes.immutable() && end <= bytes.len() {
            unsafe { bytes.slice_mut()[start..end].fill(byte) };
        }
        return Ok(undefined);
    } else {
        let text = Text::read(&ctx, &value)?;
        let encoding = arg(&ctx, &args, 4);
        let encoding = match encoding.as_string() {
            Some(name) => Encoding::parse(&name.to_string()?, Encoding::Utf8),
            None => Encoding::Utf8,
        };
        let bytes = view(&ctx, &buffer)?;
        if bytes.immutable() || end > bytes.len() {
            return Ok(undefined);
        }
        let dst = unsafe { &mut bytes.slice_mut()[start..end] };
        pattern_length = match encoding {
            Encoding::Utf8 | Encoding::Ucs2 => {
                let encoded = if encoding == Encoding::Utf8 {
                    let mut utf8 = vec![0; text.utf8_len()];
                    text.write_utf8(&mut utf8);
                    utf8
                } else {
                    let mut ucs2 = vec![0; text.len() * 2];
                    text.write(&mut ucs2, Encoding::Ucs2);
                    ucs2
                };
                let n = encoded.len().min(fill_length);
                dst[..n].copy_from_slice(&encoded[..n]);
                encoded.len()
            }
            _ => text.write(dst, encoding),
        };
    }
    if pattern_length >= fill_length {
        return Ok(undefined);
    }
    if pattern_length == 0 {
        return Ok(code(-1));
    }
    let bytes = view(&ctx, &buffer)?;
    let dst = unsafe { &mut bytes.slice_mut()[start..end] };
    let mut filled = pattern_length;
    while filled < fill_length {
        let n = filled.min(fill_length - filled);
        dst.copy_within(..n, filled);
        filled += n;
    }
    Ok(undefined)
}

/// `IndexOfOffset`.
fn index_of_offset(length: usize, offset: i64, needle_length: i64, forward: bool) -> i64 {
    let length = length as i64;
    if offset < 0 {
        if offset + length >= 0 {
            length + offset
        } else if forward || needle_length == 0 {
            0
        } else {
            -1
        }
    } else if offset + needle_length <= length {
        offset
    } else if needle_length == 0 {
        length
    } else if forward {
        -1
    } else {
        length - 1
    }
}

/// nbytes' `SearchString`: the first match at or after `start`, or the last
/// at or before it; `haystack.len()` when there is none.
fn search<T: PartialEq + Copy>(haystack: &[T], needle: &[T], start: usize, forward: bool) -> usize {
    let none = haystack.len();
    if haystack.len() < needle.len() {
        return none;
    }
    let last = haystack.len() - needle.len();
    let at = |p: usize| haystack[p..p + needle.len()] == *needle;
    if forward {
        (start..=last).find(|&p| at(p)).unwrap_or(none)
    } else {
        (0..=start.min(last)).rev().find(|&p| at(p)).unwrap_or(none)
    }
}

fn search_bytes(haystack: &[u8], needle: &[u8], start: usize, forward: bool) -> usize {
    let none = haystack.len();
    if haystack.len() < needle.len() {
        return none;
    }
    let last = haystack.len() - needle.len();
    if forward {
        if start > last {
            return none;
        }
        memchr::memmem::find(&haystack[start..], needle).map_or(none, |p| p + start)
    } else {
        let end = start.min(last) + needle.len();
        memchr::memmem::rfind(&haystack[..end], needle).unwrap_or(none)
    }
}

/// The range checks `IndexOfString` and `IndexOfBuffer` share: the offset
/// to search from and the end of the range, or the answer itself.
struct Range {
    offset: usize,
    end: usize,
}

fn search_range(
    haystack_length: usize,
    needle_length: usize,
    offset: i64,
    end: i64,
    forward: bool,
    ucs2: bool,
) -> std::result::Result<Range, f64> {
    let mut search_end = end.max(0).min(haystack_length as i64) as usize;
    if ucs2 {
        search_end &= !1;
    }
    let opt_offset = index_of_offset(haystack_length, offset, needle_length as i64, forward);
    if needle_length == 0 {
        return Err(opt_offset.min(search_end as i64) as f64);
    }
    if haystack_length == 0 || opt_offset <= -1 {
        return Err(-1.0);
    }
    let mut offset = opt_offset as usize;
    if !forward && offset >= search_end {
        if search_end == 0 {
            return Err(-1.0);
        }
        offset = search_end - 1;
    } else if forward && offset >= search_end {
        return Err(-1.0);
    }
    if ucs2 && forward {
        offset += offset % 2;
        if offset >= search_end {
            return Err(-1.0);
        }
    }
    if (forward && needle_length + offset > search_end) || needle_length > search_end {
        return Err(-1.0);
    }
    Ok(Range {
        offset,
        end: search_end,
    })
}

fn found(result: usize, search_end: usize) -> f64 {
    if result >= search_end {
        -1.0
    } else {
        result as f64
    }
}

fn pairs(bytes: &[u8]) -> &[[u8; 2]] {
    bytes.as_chunks::<2>().0
}

/// `indexOfString(buffer, needle, offset, encoding, isForward, end)`.
fn index_of_string<'js>(ctx: Ctx<'js>, args: Args<'js>) -> Result<f64> {
    let buffer = arg(&ctx, &args, 0);
    let needle = Text::read(&ctx, &arg(&ctx, &args, 1))?;
    let offset = integer(&arg(&ctx, &args, 2));
    let encoding = Encoding::from_id(integer(&arg(&ctx, &args, 3))).unwrap_or(Encoding::Utf8);
    let forward = arg(&ctx, &args, 4).as_bool().unwrap_or(false);
    let end = integer(&arg(&ctx, &args, 5));
    let bytes = view(&ctx, &buffer)?;
    let ucs2 = encoding == Encoding::Ucs2;
    let haystack = unsafe { bytes.slice() };
    let haystack = if ucs2 {
        &haystack[..haystack.len() & !1]
    } else {
        haystack
    };
    let needle_length = needle.size(encoding);
    let range = match search_range(haystack.len(), needle_length, offset, end, forward, ucs2) {
        Ok(range) => range,
        Err(answer) => return Ok(answer),
    };
    let result = match encoding {
        Encoding::Ucs2 => {
            if range.end < 2 || needle.len() < 1 {
                return Ok(-1.0);
            }
            let units: Vec<[u8; 2]> = needle
                .units()
                .iter()
                .map(|unit| unit.to_le_bytes())
                .collect();
            let haystack = pairs(&haystack[..range.end]);
            search(haystack, &units, range.offset / 2, forward) * 2
        }
        Encoding::Utf8 => {
            let mut utf8 = vec![0; needle_length];
            needle.write_utf8(&mut utf8);
            search_bytes(&haystack[..range.end], &utf8, range.offset, forward)
        }
        Encoding::Ascii | Encoding::Latin1 => {
            let mut latin1 = vec![0; needle_length];
            needle.write(&mut latin1, encoding);
            search_bytes(&haystack[..range.end], &latin1, range.offset, forward)
        }
        _ => range.end,
    };
    Ok(found(result, range.end))
}

/// `indexOfBuffer(buffer, needle, offset, encoding, isForward, end)`.
fn index_of_buffer<'js>(ctx: Ctx<'js>, args: Args<'js>) -> Result<f64> {
    let offset = integer(&arg(&ctx, &args, 2));
    let encoding = Encoding::from_id(integer(&arg(&ctx, &args, 3))).unwrap_or(Encoding::Utf8);
    let forward = arg(&ctx, &args, 4).as_bool().unwrap_or(false);
    let end = integer(&arg(&ctx, &args, 5));
    let haystack = unsafe { view(&ctx, &arg(&ctx, &args, 0))?.slice() };
    let needle = unsafe { view(&ctx, &arg(&ctx, &args, 1))?.slice() };
    let ucs2 = encoding == Encoding::Ucs2;
    let range = match search_range(haystack.len(), needle.len(), offset, end, forward, ucs2) {
        Ok(range) => range,
        Err(answer) => return Ok(answer),
    };
    let result = if ucs2 {
        if range.end < 2 || needle.len() < 2 {
            return Ok(-1.0);
        }
        search(
            pairs(&haystack[..range.end]),
            pairs(needle),
            range.offset / 2,
            forward,
        ) * 2
    } else {
        search_bytes(&haystack[..range.end], needle, range.offset, forward)
    };
    Ok(found(result, range.end))
}

/// `indexOfNumber(buffer, needle, offset, isForward, end)`.
fn index_of_number<'js>(ctx: Ctx<'js>, args: Args<'js>) -> Result<f64> {
    let needle = number(&arg(&ctx, &args, 1)) as u32 as u8;
    let offset = integer(&arg(&ctx, &args, 2));
    let forward = arg(&ctx, &args, 3).as_bool().unwrap_or(false);
    let end = integer(&arg(&ctx, &args, 4));
    let haystack = unsafe { view(&ctx, &arg(&ctx, &args, 0))?.slice() };
    let opt_offset = index_of_offset(haystack.len(), offset, 1, forward);
    if opt_offset <= -1 || haystack.is_empty() {
        return Ok(-1.0);
    }
    let offset = opt_offset as usize;
    let search_end = end.max(0).min(haystack.len() as i64) as usize;
    let position = if forward {
        if offset >= search_end {
            return Ok(-1.0);
        }
        memchr::memchr(needle, &haystack[offset..search_end]).map(|p| p + offset)
    } else {
        let backward_end = (offset + 1).min(search_end);
        if backward_end == 0 {
            return Ok(-1.0);
        }
        memchr::memrchr(needle, &haystack[..backward_end])
    };
    Ok(position.map_or(-1.0, |p| p as f64))
}

fn swap<'js>(ctx: Ctx<'js>, buffer: Value<'js>, size: usize) -> Result<()> {
    let bytes = view(&ctx, &buffer)?;
    if bytes.immutable() {
        return Ok(());
    }
    for chunk in unsafe { bytes.slice_mut() }.chunks_exact_mut(size) {
        chunk.reverse();
    }
    Ok(())
}

/// `mask(source, destination, offset, length, mask)`: the WebSocket
/// masking XOR; false for an immutable destination.
fn mask<'js>(ctx: Ctx<'js>, args: Args<'js>) -> Result<bool> {
    let offset = number(&arg(&ctx, &args, 2)) as usize;
    let length = number(&arg(&ctx, &args, 3)) as usize;
    let key = number(&arg(&ctx, &args, 4)) as u32;
    let source_value = arg(&ctx, &args, 0);
    let destination_value = arg(&ctx, &args, 1);
    let destination = view(&ctx, &destination_value)?;
    if destination.immutable() {
        return Ok(false);
    }
    if length == 0 {
        return Ok(true);
    }
    let source = if source_value == destination_value {
        destination
    } else {
        view(&ctx, &source_value)?
    };
    if length > source.len() || offset > destination.len() || length > destination.len() - offset {
        return Err(out_of_range(&ctx));
    }
    let pattern = key.to_le_bytes();
    let input = unsafe { source.slice()[..length].to_vec() };
    let output = unsafe { &mut destination.slice_mut()[offset..offset + length] };
    for (i, (out, byte)) in output.iter_mut().zip(input).enumerate() {
        *out = byte ^ pattern[i & 3];
    }
    Ok(true)
}

/// `btoa(string)`: base64, or -1 for a unit above U+00FF.
fn btoa<'js>(ctx: Ctx<'js>, input: Value<'js>) -> Result<Value<'js>> {
    match string_arg(&ctx, &input)? {
        Text::Latin1(bytes) => {
            string_bytes::string_from_latin1(&ctx, &string_bytes::base64_encode(&bytes, false))
        }
        Text::Utf16(_) => Ok(Value::new_int(ctx.clone(), -1)),
    }
}

/// `atob(string)`: the decoded bytes as a one-byte string, or -1 (one
/// character left over) or -2 (invalid character).
fn atob<'js>(ctx: Ctx<'js>, input: Value<'js>) -> Result<Value<'js>> {
    let decoded = match string_arg(&ctx, &input)? {
        Text::Latin1(bytes) => string_bytes::forgiving_base64_decode(&bytes),
        Text::Utf16(_) => Err(-2),
    };
    match decoded {
        Ok(bytes) => string_bytes::string_from_latin1(&ctx, &bytes),
        Err(code) => Ok(Value::new_int(ctx.clone(), code)),
    }
}

/// `copyArrayBuffer(destination, destinationOffset, source, sourceOffset,
/// bytesToCopy)`.
fn copy_array_buffer<'js>(ctx: Ctx<'js>, args: Args<'js>) -> Result<()> {
    let destination_offset = number(&arg(&ctx, &args, 1)) as usize;
    let source_offset = number(&arg(&ctx, &args, 3)) as usize;
    let n = number(&arg(&ctx, &args, 4)) as usize;
    let destination = contents(&ctx, &arg(&ctx, &args, 0))?;
    let source = contents(&ctx, &arg(&ctx, &args, 2))?;
    if destination_offset + n > destination.len() || source_offset + n > source.len() {
        return Err(out_of_range(&ctx));
    }
    unsafe {
        std::ptr::copy(
            source.ptr().add(source_offset),
            destination.ptr().add(destination_offset),
            n,
        )
    };
    Ok(())
}

/// `arrayBufferAlignedOffset(arrayBuffer, alignment)`: the offset of the
/// first byte whose address is a multiple of `alignment`.
fn array_buffer_aligned_offset<'js>(
    ctx: Ctx<'js>,
    buffer: Value<'js>,
    alignment: f64,
) -> Result<f64> {
    let alignment = alignment as usize;
    let bytes = contents(&ctx, &buffer)?;
    if alignment == 0 || !alignment.is_power_of_two() || bytes.len() == 0 {
        return Ok(0.0);
    }
    let start = bytes.ptr() as usize;
    Ok(((alignment - (start & (alignment - 1))) & (alignment - 1)) as f64)
}

/// The natives object `bindings/buffer.js` builds the binding from.
pub(crate) fn natives<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
    string_bytes::learn_classes(ctx)?;
    let natives = Object::new(ctx.clone())?;
    let set = |name: &str, function: Function<'js>| -> Result<()> {
        function.set_name(name)?;
        natives.set(name, function)
    };
    for (name, encoding) in [
        ("ascii", Encoding::Ascii),
        ("base64", Encoding::Base64),
        ("base64url", Encoding::Base64Url),
        ("latin1", Encoding::Latin1),
        ("hex", Encoding::Hex),
        ("ucs2", Encoding::Ucs2),
        ("utf8", Encoding::Utf8),
    ] {
        set(
            &format!("{name}Slice"),
            Function::new(ctx.clone(), move |ctx: Ctx<'js>, args: Args<'js>| {
                slice(ctx, args, encoding)
            })?,
        )?;
        let write = Function::new(ctx.clone(), move |ctx: Ctx<'js>, args: Args<'js>| {
            write(ctx, args, encoding)
        })?;
        match encoding {
            Encoding::Ascii | Encoding::Latin1 | Encoding::Utf8 => {
                set(&format!("{name}WriteStatic"), write)?
            }
            _ => set(&format!("{name}Write"), write)?,
        }
    }
    set(
        "byteLengthUtf8",
        Function::new(ctx.clone(), byte_length_utf8)?,
    )?;
    set("copy", Function::new(ctx.clone(), copy)?)?;
    set("compare", Function::new(ctx.clone(), compare)?)?;
    set("compareOffset", Function::new(ctx.clone(), compare_offset)?)?;
    set("fill", Function::new(ctx.clone(), fill)?)?;
    set(
        "indexOfBuffer",
        Function::new(ctx.clone(), index_of_buffer)?,
    )?;
    set(
        "indexOfNumber",
        Function::new(ctx.clone(), index_of_number)?,
    )?;
    set(
        "indexOfString",
        Function::new(ctx.clone(), index_of_string)?,
    )?;
    set(
        "copyArrayBuffer",
        Function::new(ctx.clone(), copy_array_buffer)?,
    )?;
    set(
        "arrayBufferAlignedOffset",
        Function::new(ctx.clone(), array_buffer_aligned_offset)?,
    )?;
    set(
        "swap16",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, buffer: Value<'js>| {
            swap(ctx, buffer, 2)
        })?,
    )?;
    set(
        "swap32",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, buffer: Value<'js>| {
            swap(ctx, buffer, 4)
        })?,
    )?;
    set(
        "swap64",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, buffer: Value<'js>| {
            swap(ctx, buffer, 8)
        })?,
    )?;
    set(
        "isUtf8",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, value: Value<'js>| -> Result<bool> {
                let bytes = contents(&ctx, &value)?;
                Ok(std::str::from_utf8(unsafe { bytes.slice() }).is_ok())
            },
        )?,
    )?;
    set(
        "isAscii",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, value: Value<'js>| -> Result<bool> {
                let bytes = contents(&ctx, &value)?;
                Ok(unsafe { bytes.slice() }.is_ascii())
            },
        )?,
    )?;
    set(
        "isLatin1",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, value: Value<'js>| -> Result<bool> {
                Ok(Text::read(&ctx, &value)?.is_latin1())
            },
        )?,
    )?;
    set(
        "stringLengthUtf8",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, value: Value<'js>| -> Result<f64> {
                let bytes = contents(&ctx, &value)?;
                Ok(string_bytes::utf8_utf16_len(unsafe { bytes.slice() }) as f64)
            },
        )?,
    )?;
    set("mask", Function::new(ctx.clone(), mask)?)?;
    set("btoa", Function::new(ctx.clone(), btoa)?)?;
    set("atob", Function::new(ctx.clone(), atob)?)?;
    natives.set("kMaxLength", string_bytes::MAX_LENGTH as f64)?;
    natives.set("kStringMaxLength", string_bytes::STRING_MAX_LENGTH as f64)?;
    Ok(natives)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_finds_first_and_last_matches() {
        assert_eq!(search_bytes(b"abcabc", b"bc", 0, true), 1);
        assert_eq!(search_bytes(b"abcabc", b"bc", 2, true), 4);
        assert_eq!(search_bytes(b"abcabc", b"bc", 5, false), 4);
        assert_eq!(search_bytes(b"abcabc", b"bc", 3, false), 1);
        assert_eq!(search_bytes(b"abcabc", b"x", 0, true), 6);
        assert_eq!(search(&[1, 2, 1, 2], &[1, 2], 3, false), 2);
        assert_eq!(search(&[1, 2, 1, 2], &[1, 2], 1, true), 2);
    }
}
