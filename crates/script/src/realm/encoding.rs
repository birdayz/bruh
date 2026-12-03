//! The natives behind `internalBinding('string_decoder')` (src/string_decoder.cc)
//! and `internalBinding('encoding_binding')` (src/encoding_binding.cc).
use rquickjs::function::Rest;
use rquickjs::{Ctx, Function, Object, Result, TypedArray, Value};

use super::buffer::{arg, view};
use super::string_bytes::{self, Encoding, Text, throw};

/// `StringDecoder`'s state, a `Buffer` of `kSize` bytes the JavaScript side
/// owns (src/string_decoder.h).
const INCOMPLETE_CHARACTERS_START: usize = 0;
const MISSING_BYTES: usize = 4;
const BUFFERED_BYTES: usize = 5;
const ENCODING_FIELD: usize = 6;
const SIZE: usize = 7;

/// A decoded chunk: one string, or a character finished from the previous
/// chunk and the string after it, which `bindings/string_decoder.js` joins
/// (`String::Concat`).
enum Decoded<'js> {
    One(Value<'js>),
    Two(Value<'js>, Value<'js>),
}

fn state<'js>(ctx: &Ctx<'js>, value: &Value<'js>) -> Result<&'static mut [u8]> {
    let bytes = view(ctx, value)?;
    if bytes.len() < SIZE {
        return Err(throw(
            ctx,
            "TypeError",
            "ERR_INVALID_ARG_TYPE",
            "argument must be a decoder state",
        ));
    }
    Ok(unsafe { bytes.slice_mut() })
}

/// `MakeString`.
fn make_string<'js>(ctx: &Ctx<'js>, data: &[u8], encoding: Encoding) -> Result<Value<'js>> {
    if encoding == Encoding::Utf8 && data.len() > string_bytes::STRING_MAX_LENGTH {
        return Err(string_bytes::string_too_long(ctx));
    }
    string_bytes::encode(ctx, data, encoding)
}

/// `StringDecoder::DecodeData`.
fn decode_data<'js>(ctx: &Ctx<'js>, state: &mut [u8], data: &[u8]) -> Result<Decoded<'js>> {
    let encoding = Encoding::from_id(state[ENCODING_FIELD] as i64).unwrap_or(Encoding::Utf8);
    if !matches!(
        encoding,
        Encoding::Utf8 | Encoding::Ucs2 | Encoding::Base64 | Encoding::Base64Url
    ) {
        return Ok(Decoded::One(make_string(ctx, data, encoding)?));
    }
    let mut data = data;
    let mut prepend = None;
    if state[MISSING_BYTES] > 0 {
        if encoding == Encoding::Utf8 {
            // An incomplete character is finished only by continuation
            // bytes; the first other byte starts a new character.
            let missing = state[MISSING_BYTES] as usize;
            for i in 0..data.len().min(missing) {
                if data[i] & 0xC0 != 0x80 {
                    state[MISSING_BYTES] = 0;
                    let buffered = state[BUFFERED_BYTES] as usize;
                    state[buffered..buffered + i].copy_from_slice(&data[..i]);
                    state[BUFFERED_BYTES] += i as u8;
                    data = &data[i..];
                    break;
                }
            }
        }
        let found = data.len().min(state[MISSING_BYTES] as usize);
        let buffered = state[BUFFERED_BYTES] as usize;
        state[buffered..buffered + found].copy_from_slice(&data[..found]);
        data = &data[found..];
        state[MISSING_BYTES] -= found as u8;
        state[BUFFERED_BYTES] += found as u8;
        if state[MISSING_BYTES] == 0 {
            let buffered = state[BUFFERED_BYTES] as usize;
            prepend = Some(make_string(ctx, &state[..buffered], encoding)?);
            state[BUFFERED_BYTES] = 0;
        }
    }
    if data.is_empty() {
        return Ok(Decoded::One(match prepend {
            Some(prepend) => prepend,
            None => string_bytes::string_from_str(ctx, "")?,
        }));
    }
    let mut nread = data.len();
    match encoding {
        Encoding::Utf8 if data[nread - 1] & 0x80 != 0 => {
            // Find where the character the last byte belongs to begins.
            let mut i = nread - 1;
            loop {
                state[BUFFERED_BYTES] += 1;
                if data[i] & 0xC0 == 0x80 {
                    if state[BUFFERED_BYTES] >= 4 || i == 0 {
                        // Invalid; the decoder replaces it.
                        state[BUFFERED_BYTES] = 0;
                        break;
                    }
                } else {
                    state[MISSING_BYTES] = if data[i] & 0xE0 == 0xC0 {
                        2
                    } else if data[i] & 0xF0 == 0xE0 {
                        3
                    } else if data[i] & 0xF8 == 0xF0 {
                        4
                    } else {
                        state[BUFFERED_BYTES] = 0;
                        break;
                    };
                    if state[BUFFERED_BYTES] >= state[MISSING_BYTES] {
                        state[MISSING_BYTES] = 0;
                        state[BUFFERED_BYTES] = 0;
                    }
                    state[MISSING_BYTES] -= state[BUFFERED_BYTES];
                    break;
                }
                i -= 1;
            }
        }
        Encoding::Ucs2 => {
            if nread % 2 == 1 {
                state[BUFFERED_BYTES] = 1;
                state[MISSING_BYTES] = 1;
            } else if data[nread - 1] & 0xFC == 0xD8 {
                state[BUFFERED_BYTES] = 2;
                state[MISSING_BYTES] = 2;
            }
        }
        Encoding::Base64 | Encoding::Base64Url => {
            state[BUFFERED_BYTES] = (nread % 3) as u8;
            if state[BUFFERED_BYTES] > 0 {
                state[MISSING_BYTES] = 3 - state[BUFFERED_BYTES];
            }
        }
        _ => {}
    }
    let buffered = state[BUFFERED_BYTES] as usize;
    if buffered > 0 {
        nread -= buffered;
        state[INCOMPLETE_CHARACTERS_START..buffered]
            .copy_from_slice(&data[nread..nread + buffered]);
    }
    let body = if nread > 0 {
        make_string(ctx, &data[..nread], encoding)?
    } else {
        string_bytes::string_from_str(ctx, "")?
    };
    Ok(match prepend {
        Some(prepend) => Decoded::Two(prepend, body),
        None => Decoded::One(body),
    })
}

/// `decode(state, chunk)`.
fn decode<'js>(ctx: Ctx<'js>, state_value: Value<'js>, chunk: Value<'js>) -> Result<Value<'js>> {
    let state = state(&ctx, &state_value)?;
    if !string_bytes::is_view(&chunk) {
        return Err(throw(
            &ctx,
            "TypeError",
            "ERR_INVALID_ARG_TYPE",
            "argument must be a buffer",
        ));
    }
    let data = unsafe { view(&ctx, &chunk)?.slice() };
    // The chunk may be the state itself; decode a copy then.
    let copy;
    let data = if data.as_ptr_range().contains(&state.as_ptr())
        || state.as_ptr_range().contains(&data.as_ptr())
    {
        copy = data.to_vec();
        &copy[..]
    } else {
        data
    };
    match decode_data(&ctx, state, data)? {
        Decoded::One(string) => Ok(string),
        Decoded::Two(prepend, body) => {
            let pair = rquickjs::Array::new(ctx.clone())?;
            pair.set(0, prepend)?;
            pair.set(1, body)?;
            Ok(pair.into_value())
        }
    }
}

/// `flush(state)`: `StringDecoder::FlushData`.
fn flush<'js>(ctx: Ctx<'js>, state_value: Value<'js>) -> Result<Value<'js>> {
    let state = state(&ctx, &state_value)?;
    let encoding = Encoding::from_id(state[ENCODING_FIELD] as i64).unwrap_or(Encoding::Utf8);
    if encoding == Encoding::Ucs2 && state[BUFFERED_BYTES] % 2 == 1 {
        // A single trailing byte is dropped, as the JavaScript decoder did.
        state[MISSING_BYTES] = state[MISSING_BYTES].wrapping_sub(1);
        state[BUFFERED_BYTES] -= 1;
    }
    let buffered = state[BUFFERED_BYTES] as usize;
    if buffered == 0 {
        return string_bytes::string_from_str(&ctx, "");
    }
    let string = make_string(&ctx, &state[..buffered], encoding)?;
    state[MISSING_BYTES] = 0;
    state[BUFFERED_BYTES] = 0;
    Ok(string)
}

/// The natives `bindings/string_decoder.js` adds to its constants.
pub(crate) fn string_decoder<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
    let natives = Object::new(ctx.clone())?;
    natives.set(
        "decode",
        Function::new(ctx.clone(), decode)?.with_name("decode")?,
    )?;
    natives.set(
        "flush",
        Function::new(ctx.clone(), flush)?.with_name("flush")?,
    )?;
    natives.set("kSize", SIZE)?;
    Ok(natives)
}

const fn is_surrogate_pair(lead: u16, trail: u16) -> bool {
    lead & 0xFC00 == 0xD800 && trail & 0xFC00 == 0xDC00
}

/// `simpleUtfEncodingLength`, including its estimate of 3 bytes for
/// U+0400..U+07FF, which Node has and which makes `encodeInto` stop short of
/// a full destination for such text past 32 units.
const fn simple_utf_encoding_length(unit: u16) -> usize {
    if unit < 0x80 {
        1
    } else if unit < 0x400 {
        2
    } else {
        3
    }
}

/// `findBestFit<char16_t>`: how many units of `data` to encode into
/// `buffer_size` bytes.
fn find_best_fit(data: &[u16], buffer_size: usize) -> usize {
    const CHUNK: usize = 257;
    const MAX_FACTOR: usize = 3;
    let length = data.len();
    let mut pos = 0;
    let mut accumulated = 0;
    let mut expansion = 1.15f64;
    while pos < length && accumulated < buffer_size {
        let remaining_input = length - pos;
        let space_remaining = buffer_size - accumulated;
        let guaranteed_to_fit = space_remaining / MAX_FACTOR;
        if guaranteed_to_fit >= remaining_input {
            return length;
        }
        let likely_to_fit = ((space_remaining as f64 / expansion) as usize).min(CHUNK);
        let fit_estimate = guaranteed_to_fit.max(likely_to_fit).max(1);
        let mut chunk_size = remaining_input.min(fit_estimate);
        if chunk_size == 1 {
            break;
        }
        let new_pos = pos + chunk_size;
        if new_pos < length && is_surrogate_pair(data[new_pos - 1], data[new_pos]) {
            chunk_size -= 1;
        }
        let chunk_utf8_length = utf8_length(&data[pos..pos + chunk_size]);
        if accumulated + chunk_utf8_length > buffer_size {
            expansion = (expansion * 1.1).max((chunk_utf8_length as f64 * 1.1) / chunk_size as f64);
        } else {
            expansion = 1.15f64.max((chunk_utf8_length as f64 * 1.1) / chunk_size as f64);
            pos += chunk_size;
            accumulated += chunk_utf8_length;
        }
    }
    while pos < length && accumulated < buffer_size {
        let extra = simple_utf_encoding_length(data[pos]);
        if accumulated + extra > buffer_size {
            break;
        }
        pos += 1;
        accumulated += extra;
    }
    if pos != 0 && pos != length && is_surrogate_pair(data[pos - 1], data[pos]) {
        if accumulated < buffer_size {
            pos += 1;
        } else {
            pos -= 1;
        }
    }
    pos
}

/// simdutf's `utf8_length_from_utf16` on well-formed UTF-16.
fn utf8_length(units: &[u16]) -> usize {
    units
        .iter()
        .map(|&unit| match unit {
            0..0x80 => 1,
            0x80..0x800 => 2,
            0xD800..0xE000 => 2,
            _ => 3,
        })
        .sum()
}

/// `encodeInto(source, destination, results)`: `results` receives (read,
/// written), as `encodeIntoResults` does in Node.
fn encode_into<'js>(ctx: Ctx<'js>, args: Rest<Value<'js>>) -> Result<()> {
    let text = Text::read(&ctx, &arg(&ctx, &args, 0))?;
    let results: TypedArray<u32> = TypedArray::from_value(arg(&ctx, &args, 2))?;
    let destination = view(&ctx, &arg(&ctx, &args, 1))?;
    let dst = if destination.immutable() {
        &mut [][..]
    } else {
        unsafe { destination.slice_mut() }
    };
    let (read, written) = match &text {
        Text::Utf16(units) if units.len() > 32 => {
            let mut length_that_fits = units.len().min(dst.len());
            if length_that_fits > 0
                && length_that_fits < units.len()
                && is_surrogate_pair(units[length_that_fits - 1], units[length_that_fits])
            {
                length_that_fits -= 1;
            }
            let data = string_bytes::well_formed(&units[..length_that_fits]);
            let read = find_best_fit(&data, dst.len());
            let (written, _) = Text::Utf16(data[..read].to_vec()).write_utf8(dst);
            (read, written)
        }
        // Short strings take V8's `WriteUtf8V2`; for one-byte strings
        // `findBestFit` computes the same longest prefix.
        _ => {
            let (written, read) = text.write_utf8(dst);
            (read, written)
        }
    };
    let out = results.as_raw().ok_or_else(|| {
        throw(
            &ctx,
            "TypeError",
            "ERR_INVALID_ARG_TYPE",
            "results must be a Uint32Array",
        )
    })?;
    let out = unsafe { std::slice::from_raw_parts_mut(out.as_ptr().cast::<u32>(), 2) };
    out[0] = read as u32;
    out[1] = written as u32;
    Ok(())
}

fn uint8_array<'js>(ctx: &Ctx<'js>, bytes: &[u8]) -> Result<Value<'js>> {
    let buffer = rquickjs::ArrayBuffer::new_copy(ctx.clone(), bytes)?;
    Ok(TypedArray::<u8>::from_arraybuffer(buffer)?.into_value())
}

/// `encodeUtf8String(source)`: a `Uint8Array`, not a `Buffer`.
fn encode_utf8_string<'js>(ctx: Ctx<'js>, source: Value<'js>) -> Result<Value<'js>> {
    let text = Text::read(&ctx, &source)?;
    let mut utf8 = vec![0; text.utf8_len()];
    text.write_utf8(&mut utf8);
    uint8_array(&ctx, &utf8)
}

/// `decodeUTF8(input, ignoreBOM, fatal)`.
fn decode_utf8<'js>(ctx: Ctx<'js>, args: Rest<Value<'js>>) -> Result<Value<'js>> {
    let input = arg(&ctx, &args, 0);
    let ignore_bom = arg(&ctx, &args, 1).as_bool() == Some(true);
    let fatal = arg(&ctx, &args, 2).as_bool() == Some(true);
    let Some(bytes) = string_bytes::bytes(&ctx, &input, true) else {
        return Err(throw(
            &ctx,
            "TypeError",
            "ERR_INVALID_ARG_TYPE",
            "The \"list\" argument must be an instance of SharedArrayBuffer, ArrayBuffer or ArrayBufferView.",
        ));
    };
    let mut data = unsafe { bytes.slice() };
    if !ignore_bom && data.starts_with(b"\xEF\xBB\xBF") {
        data = &data[3..];
    }
    if fatal && std::str::from_utf8(data).is_err() {
        return Err(throw(
            &ctx,
            "TypeError",
            "ERR_ENCODING_INVALID_ENCODED_DATA",
            "The encoded data was not valid for encoding utf-8",
        ));
    }
    string_bytes::string_from_utf8(&ctx, data)
}

/// The input as `Utf8Value` gives it to ada: lone surrogates as U+FFFD.
fn utf8_value<'js>(ctx: &Ctx<'js>, value: &Value<'js>) -> Result<String> {
    let text = Text::read(ctx, value)?;
    let mut utf8 = vec![0; text.utf8_len()];
    text.write_utf8(&mut utf8);
    Ok(String::from_utf8(utf8).expect("well-formed"))
}

/// `ada::idna::to_ascii`: ASCII input is only lowercased, as ada does;
/// anything else goes through UTS #46 (the `idna` crate standing in for
/// ada's tables). An invalid domain is the empty string.
fn to_ascii<'js>(ctx: Ctx<'js>, input: Value<'js>) -> Result<String> {
    let input = utf8_value(&ctx, &input)?;
    if input.is_ascii() {
        return Ok(input.to_ascii_lowercase());
    }
    Ok(idna::domain_to_ascii(&input).unwrap_or_default())
}

/// `ada::idna::to_unicode`: each `xn--` label decoded when it decodes to a
/// valid, already-mapped non-ASCII label; every other label as it is.
fn to_unicode<'js>(ctx: Ctx<'js>, input: Value<'js>) -> Result<String> {
    let input = utf8_value(&ctx, &input)?;
    let labels: Vec<String> = input
        .split('.')
        .map(|label| {
            let decoded = label
                .strip_prefix("xn--")
                .filter(|_| label.is_ascii())
                .and_then(idna::punycode::decode_to_string)
                .filter(|decoded| !decoded.is_ascii())
                .filter(|decoded| {
                    let (mapped, result) = idna::domain_to_unicode(decoded);
                    result.is_ok() && mapped == *decoded && !decoded.contains('.')
                });
            decoded.unwrap_or_else(|| label.to_owned())
        })
        .collect();
    Ok(labels.join("."))
}

/// The natives `bindings/encoding.js` builds `encoding_binding` from.
pub(crate) fn encoding_binding<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
    let natives = Object::new(ctx.clone())?;
    natives.set(
        "encodeInto",
        Function::new(ctx.clone(), encode_into)?.with_name("encodeInto")?,
    )?;
    natives.set(
        "encodeUtf8String",
        Function::new(ctx.clone(), encode_utf8_string)?.with_name("encodeUtf8String")?,
    )?;
    natives.set(
        "decodeUTF8",
        Function::new(ctx.clone(), decode_utf8)?.with_name("decodeUTF8")?,
    )?;
    natives.set(
        "toASCII",
        Function::new(ctx.clone(), to_ascii)?.with_name("toASCII")?,
    )?;
    natives.set(
        "toUnicode",
        Function::new(ctx.clone(), to_unicode)?.with_name("toUnicode")?,
    )?;
    Ok(natives)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn best_fit_keeps_nodes_estimate_for_cyrillic() {
        let text: Vec<u16> = "д".repeat(40).encode_utf16().collect();
        assert_eq!(find_best_fit(&text, 12), 5);
        let emoji: Vec<u16> = "😀".repeat(20).encode_utf16().collect();
        assert_eq!(find_best_fit(&emoji, 6), 2);
    }
}
