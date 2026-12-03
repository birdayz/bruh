//! `internalBinding('constants')`, built the way src/node_constants.cc builds
//! it: each group in Node's order, each platform constant only where this
//! platform's C library defines it (Node's `#ifdef`s are the `cfg`s here).
//! The values come from the `libc` crate for the target being compiled.
//!
//! libuv's own constants (`UV_*`) and the constants of Node's bundled
//! libraries (OpenSSL, zlib, Brotli, zstd) do not depend on the platform; they
//! are the values the Node release was built with.
use rquickjs::{Ctx, Object};

/// The `constants` binding: `{os, fs, crypto, zlib, trace, internal}`, every
/// object with a null prototype as Node creates them.
pub(crate) fn build<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Object<'js>> {
    let target = group(ctx)?;
    let os = group(ctx)?;
    // libuv's uv.h: UV_UDP_REUSEADDR = 4.
    os.set("UV_UDP_REUSEADDR", 4)?;
    os.set("dlopen", dlopen(ctx)?)?;
    os.set("errno", errno(ctx)?)?;
    os.set("signals", signals(ctx)?)?;
    os.set("priority", fill(ctx, PRIORITY)?)?;
    target.set("os", os)?;
    target.set("fs", fs(ctx)?)?;
    target.set("crypto", crypto(ctx)?)?;
    let zlib = fill(ctx, ZLIB_BEFORE_CHUNK)?;
    // node_zlib.cc: Z_MAX_CHUNK is std::numeric_limits<double>::infinity().
    zlib.set("Z_MAX_CHUNK", f64::INFINITY)?;
    for (name, value) in ZLIB_AFTER_CHUNK {
        zlib.set(*name, *value)?;
    }
    target.set("zlib", zlib)?;
    target.set("trace", fill(ctx, TRACE)?)?;
    target.set("internal", fill(ctx, INTERNAL)?)?;
    Ok(target)
}

/// An object with a null prototype, as `Object::New(isolate, Null(isolate), ...)`.
fn group<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Object<'js>> {
    let object = Object::new(ctx.clone())?;
    object.set_prototype(None)?;
    Ok(object)
}

fn fill<'js>(ctx: &Ctx<'js>, entries: &[(&str, i64)]) -> rquickjs::Result<Object<'js>> {
    let object = group(ctx)?;
    for (name, value) in entries {
        object.set(*name, *value)?;
    }
    Ok(object)
}

/// `(name, value)` for each named libc constant the platform defines; a
/// `#[cfg(...)]` before a name stands for Node's `#ifdef NAME`.
macro_rules! libc_table {
    ($($(#[$cfg:meta])* $name:ident),* $(,)?) => {
        &[$($(#[$cfg])* (stringify!($name), libc::$name as i64)),*]
    };
}

/// The errno names src/node_constants.cc defines, in its order.
#[cfg(unix)]
const ERRNO: &[(&str, i64)] = libc_table![
    E2BIG,
    EACCES,
    EADDRINUSE,
    EADDRNOTAVAIL,
    EAFNOSUPPORT,
    EAGAIN,
    EALREADY,
    EBADF,
    EBADMSG,
    EBUSY,
    ECANCELED,
    ECHILD,
    ECONNABORTED,
    ECONNREFUSED,
    ECONNRESET,
    EDEADLK,
    EDESTADDRREQ,
    EDOM,
    EDQUOT,
    EEXIST,
    EFAULT,
    EFBIG,
    EHOSTUNREACH,
    EIDRM,
    EILSEQ,
    EINPROGRESS,
    EINTR,
    EINVAL,
    EIO,
    EISCONN,
    EISDIR,
    ELOOP,
    EMFILE,
    EMLINK,
    EMSGSIZE,
    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    EMULTIHOP,
    ENAMETOOLONG,
    ENETDOWN,
    ENETRESET,
    ENETUNREACH,
    ENFILE,
    ENOBUFS,
    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    ENODATA,
    ENODEV,
    ENOENT,
    ENOEXEC,
    ENOLCK,
    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    ENOLINK,
    ENOMEM,
    ENOMSG,
    ENOPROTOOPT,
    ENOSPC,
    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    ENOSR,
    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    ENOSTR,
    ENOSYS,
    ENOTCONN,
    ENOTDIR,
    ENOTEMPTY,
    ENOTSOCK,
    ENOTSUP,
    ENOTTY,
    ENXIO,
    EOPNOTSUPP,
    EOVERFLOW,
    EPERM,
    EPIPE,
    EPROTO,
    EPROTONOSUPPORT,
    EPROTOTYPE,
    ERANGE,
    EROFS,
    ESPIPE,
    ESRCH,
    ESTALE,
    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    ETIME,
    ETIMEDOUT,
    ETXTBSY,
    EWOULDBLOCK,
    EXDEV,
];
// Node's Windows build defines the CRT errno values and the WSA* codes; this
// runtime does not target Windows yet.
#[cfg(not(unix))]
const ERRNO: &[(&str, i64)] = &[];

/// The name of system error `errno`, as node::errors::errno_string gives it
/// for the errno names this platform defines.
pub(crate) fn errno_name(errno: i32) -> Option<&'static str> {
    ERRNO
        .iter()
        .find(|(_, value)| *value == errno as i64)
        .map(|(name, _)| *name)
}

fn errno<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Object<'js>> {
    fill(ctx, ERRNO)
}

/// The signal names src/node_constants.cc defines, in its order.
#[cfg(unix)]
const SIGNALS: &[(&str, i64)] = libc_table![
    SIGHUP,
    SIGINT,
    SIGQUIT,
    SIGILL,
    SIGTRAP,
    SIGABRT,
    SIGIOT,
    SIGBUS,
    SIGFPE,
    SIGKILL,
    SIGUSR1,
    SIGSEGV,
    SIGUSR2,
    SIGPIPE,
    SIGALRM,
    SIGTERM,
    SIGCHLD,
    #[cfg(all(
        any(target_os = "linux", target_os = "android"),
        not(any(target_arch = "mips", target_arch = "mips64", target_arch = "sparc64"))
    ))]
    SIGSTKFLT,
    SIGCONT,
    SIGSTOP,
    SIGTSTP,
    SIGTTIN,
    SIGTTOU,
    SIGURG,
    SIGXCPU,
    SIGXFSZ,
    SIGVTALRM,
    SIGPROF,
    SIGWINCH,
    SIGIO,
    #[cfg(any(target_os = "linux", target_os = "android"))]
    SIGPOLL,
    #[cfg(any(target_os = "linux", target_os = "android"))]
    SIGPWR,
    #[cfg(any(
        target_vendor = "apple",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly"
    ))]
    SIGINFO,
    SIGSYS,
];
#[cfg(not(unix))]
const SIGNALS: &[(&str, i64)] = &[];

fn signals<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Object<'js>> {
    fill(ctx, SIGNALS)
}

/// libuv's UV_PRIORITY_* (uv.h), the same on every Unix.
const PRIORITY: &[(&str, i64)] = &[
    ("PRIORITY_LOW", 19),
    ("PRIORITY_BELOW_NORMAL", 10),
    ("PRIORITY_NORMAL", 0),
    ("PRIORITY_ABOVE_NORMAL", -7),
    ("PRIORITY_HIGH", -14),
    ("PRIORITY_HIGHEST", -20),
];

fn dlopen<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Object<'js>> {
    #[cfg(unix)]
    const DLOPEN: &[(&str, i64)] = libc_table![
        RTLD_LAZY,
        RTLD_NOW,
        RTLD_GLOBAL,
        RTLD_LOCAL,
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        RTLD_DEEPBIND,
    ];
    #[cfg(not(unix))]
    const DLOPEN: &[(&str, i64)] = &[];
    fill(ctx, DLOPEN)
}

fn fs<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Object<'js>> {
    let fs = fill(
        ctx,
        &[
            // libuv's uv.h.
            ("UV_FS_SYMLINK_DIR", 1),
            ("UV_FS_SYMLINK_JUNCTION", 2),
        ],
    )?;
    #[cfg(unix)]
    {
        let access: &[(&str, i64)] = libc_table![O_RDONLY, O_WRONLY, O_RDWR];
        for (name, value) in access {
            fs.set(*name, *value)?;
        }
        // libuv's uv_dirent_type_t.
        for (name, value) in [
            ("UV_DIRENT_UNKNOWN", 0),
            ("UV_DIRENT_FILE", 1),
            ("UV_DIRENT_DIR", 2),
            ("UV_DIRENT_LINK", 3),
            ("UV_DIRENT_FIFO", 4),
            ("UV_DIRENT_SOCKET", 5),
            ("UV_DIRENT_CHAR", 6),
            ("UV_DIRENT_BLOCK", 7),
        ] {
            fs.set(name, value)?;
        }
        let modes: &[(&str, i64)] = libc_table![
            S_IFMT, S_IFREG, S_IFDIR, S_IFCHR, S_IFBLK, S_IFIFO, S_IFLNK, S_IFSOCK, O_CREAT,
            O_EXCL,
        ];
        for (name, value) in modes {
            fs.set(*name, *value)?;
        }
        // Windows-only open flags honored by libuv; 0 on other platforms.
        for name in [
            "UV_FS_O_FILEMAP",
            "UV_FS_O_TEMPORARY",
            "UV_FS_O_SHORT_LIVED",
            "UV_FS_O_SEQUENTIAL",
            "UV_FS_O_RANDOM",
        ] {
            fs.set(name, 0)?;
        }
        let flags: &[(&str, i64)] = libc_table![
            O_NOCTTY,
            O_TRUNC,
            O_APPEND,
            O_DIRECTORY,
            #[cfg(any(target_os = "linux", target_os = "android"))]
            O_NOATIME,
            O_NOFOLLOW,
            O_SYNC,
            O_DSYNC,
            #[cfg(target_vendor = "apple")]
            O_SYMLINK,
            #[cfg(any(
                target_os = "linux",
                target_os = "android",
                target_os = "freebsd",
                target_os = "netbsd",
                target_os = "dragonfly"
            ))]
            O_DIRECT,
            O_NONBLOCK,
            S_IRWXU,
            S_IRUSR,
            S_IWUSR,
            S_IXUSR,
            S_IRWXG,
            S_IRGRP,
            S_IWGRP,
            S_IXGRP,
            S_IRWXO,
            S_IROTH,
            S_IWOTH,
            S_IXOTH,
            F_OK,
            R_OK,
            W_OK,
            X_OK,
        ];
        for (name, value) in flags {
            fs.set(*name, *value)?;
        }
    }
    // libuv's uv.h, each also under Node's portable name.
    for (name, value) in [
        ("UV_FS_COPYFILE_EXCL", 1),
        ("COPYFILE_EXCL", 1),
        ("UV_FS_COPYFILE_FICLONE", 2),
        ("COPYFILE_FICLONE", 2),
        ("UV_FS_COPYFILE_FICLONE_FORCE", 4),
        ("COPYFILE_FICLONE_FORCE", 4),
    ] {
        fs.set(name, value)?;
    }
    Ok(fs)
}

/// The constants of the OpenSSL Node v26 bundles. This runtime has no crypto
/// module (its `config` binding reports `hasOpenSSL: false`, under which Node
/// would define none of these); they are kept so `crypto.constants` and
/// `os.constants`-style introspection match a stock Node build.
fn crypto<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Object<'js>> {
    let crypto = fill(ctx, CRYPTO_BEFORE_CIPHERS)?;
    crypto.set("defaultCoreCipherList", DEFAULT_CIPHER_LIST_CORE)?;
    for (name, value) in CRYPTO_AFTER_CIPHERS {
        crypto.set(*name, *value)?;
    }
    Ok(crypto)
}

/// src/node_constants.h.
const DEFAULT_CIPHER_LIST_CORE: &str = "TLS_AES_256_GCM_SHA384:TLS_CHACHA20_POLY1305_SHA256:TLS_AES_128_GCM_SHA256:ECDHE-RSA-AES128-GCM-SHA256:ECDHE-ECDSA-AES128-GCM-SHA256:ECDHE-RSA-AES256-GCM-SHA384:ECDHE-ECDSA-AES256-GCM-SHA384:DHE-RSA-AES128-GCM-SHA256:ECDHE-RSA-AES128-SHA256:DHE-RSA-AES128-SHA256:ECDHE-RSA-AES256-SHA384:DHE-RSA-AES256-SHA384:ECDHE-RSA-AES256-SHA256:DHE-RSA-AES256-SHA256:HIGH:!aNULL:!eNULL:!EXPORT:!DES:!RC4:!MD5:!PSK:!SRP:!CAMELLIA";

const CRYPTO_BEFORE_CIPHERS: &[(&str, i64)] = &[
    ("OPENSSL_VERSION_NUMBER", 811597888),
    ("SSL_OP_ALL", 2147485776),
    ("SSL_OP_ALLOW_NO_DHE_KEX", 1024),
    ("SSL_OP_ALLOW_UNSAFE_LEGACY_RENEGOTIATION", 262144),
    ("SSL_OP_CIPHER_SERVER_PREFERENCE", 4194304),
    ("SSL_OP_CISCO_ANYCONNECT", 32768),
    ("SSL_OP_COOKIE_EXCHANGE", 8192),
    ("SSL_OP_CRYPTOPRO_TLSEXT_BUG", 2147483648),
    ("SSL_OP_DONT_INSERT_EMPTY_FRAGMENTS", 2048),
    ("SSL_OP_LEGACY_SERVER_CONNECT", 4),
    ("SSL_OP_NO_COMPRESSION", 131072),
    ("SSL_OP_NO_ENCRYPT_THEN_MAC", 524288),
    ("SSL_OP_NO_QUERY_MTU", 4096),
    ("SSL_OP_NO_RENEGOTIATION", 1073741824),
    ("SSL_OP_NO_SESSION_RESUMPTION_ON_RENEGOTIATION", 65536),
    ("SSL_OP_NO_SSLv2", 0),
    ("SSL_OP_NO_SSLv3", 33554432),
    ("SSL_OP_NO_TICKET", 16384),
    ("SSL_OP_NO_TLSv1", 67108864),
    ("SSL_OP_NO_TLSv1_1", 268435456),
    ("SSL_OP_NO_TLSv1_2", 134217728),
    ("SSL_OP_NO_TLSv1_3", 536870912),
    ("SSL_OP_PRIORITIZE_CHACHA", 2097152),
    ("SSL_OP_TLS_ROLLBACK_BUG", 8388608),
    ("ENGINE_METHOD_RSA", 1),
    ("ENGINE_METHOD_DSA", 2),
    ("ENGINE_METHOD_DH", 4),
    ("ENGINE_METHOD_RAND", 8),
    ("ENGINE_METHOD_EC", 2048),
    ("ENGINE_METHOD_CIPHERS", 64),
    ("ENGINE_METHOD_DIGESTS", 128),
    ("ENGINE_METHOD_PKEY_METHS", 512),
    ("ENGINE_METHOD_PKEY_ASN1_METHS", 1024),
    ("ENGINE_METHOD_ALL", 65535),
    ("ENGINE_METHOD_NONE", 0),
    ("DH_CHECK_P_NOT_SAFE_PRIME", 2),
    ("DH_CHECK_P_NOT_PRIME", 1),
    ("DH_UNABLE_TO_CHECK_GENERATOR", 4),
    ("DH_NOT_SUITABLE_GENERATOR", 8),
    ("RSA_PKCS1_PADDING", 1),
    ("RSA_SSLV23_PADDING", 2),
    ("RSA_NO_PADDING", 3),
    ("RSA_PKCS1_OAEP_PADDING", 4),
    ("RSA_X931_PADDING", 5),
    ("RSA_PKCS1_PSS_PADDING", 6),
    ("RSA_PSS_SALTLEN_DIGEST", -1),
    ("RSA_PSS_SALTLEN_MAX_SIGN", -2),
    ("RSA_PSS_SALTLEN_AUTO", -2),
];

const CRYPTO_AFTER_CIPHERS: &[(&str, i64)] = &[
    ("TLS1_VERSION", 769),
    ("TLS1_1_VERSION", 770),
    ("TLS1_2_VERSION", 771),
    ("TLS1_3_VERSION", 772),
    ("POINT_CONVERSION_COMPRESSED", 2),
    ("POINT_CONVERSION_UNCOMPRESSED", 4),
    ("POINT_CONVERSION_HYBRID", 6),
];

/// src/node_zlib.cc DefineZlibConstants, with the bundled zlib, Brotli and
/// zstd headers' values; Z_MAX_CHUNK (infinity) goes between the halves.
const ZLIB_BEFORE_CHUNK: &[(&str, i64)] = &[
    ("Z_NO_FLUSH", 0),
    ("Z_PARTIAL_FLUSH", 1),
    ("Z_SYNC_FLUSH", 2),
    ("Z_FULL_FLUSH", 3),
    ("Z_FINISH", 4),
    ("Z_BLOCK", 5),
    ("Z_OK", 0),
    ("Z_STREAM_END", 1),
    ("Z_NEED_DICT", 2),
    ("Z_ERRNO", -1),
    ("Z_STREAM_ERROR", -2),
    ("Z_DATA_ERROR", -3),
    ("Z_MEM_ERROR", -4),
    ("Z_BUF_ERROR", -5),
    ("Z_VERSION_ERROR", -6),
    ("Z_NO_COMPRESSION", 0),
    ("Z_BEST_SPEED", 1),
    ("Z_BEST_COMPRESSION", 9),
    ("Z_DEFAULT_COMPRESSION", -1),
    ("Z_FILTERED", 1),
    ("Z_HUFFMAN_ONLY", 2),
    ("Z_RLE", 3),
    ("Z_FIXED", 4),
    ("Z_DEFAULT_STRATEGY", 0),
    ("ZLIB_VERNUM", 4896),
    ("DEFLATE", 1),
    ("INFLATE", 2),
    ("GZIP", 3),
    ("GUNZIP", 4),
    ("DEFLATERAW", 5),
    ("INFLATERAW", 6),
    ("UNZIP", 7),
    ("BROTLI_DECODE", 8),
    ("BROTLI_ENCODE", 9),
    ("ZSTD_DECOMPRESS", 11),
    ("ZSTD_COMPRESS", 10),
    ("Z_MIN_WINDOWBITS", 8),
    ("Z_MAX_WINDOWBITS", 15),
    ("Z_DEFAULT_WINDOWBITS", 15),
    ("Z_MIN_CHUNK", 64),
];

const ZLIB_AFTER_CHUNK: &[(&str, i64)] = &[
    ("Z_DEFAULT_CHUNK", 16384),
    ("Z_MIN_MEMLEVEL", 1),
    ("Z_MAX_MEMLEVEL", 9),
    ("Z_DEFAULT_MEMLEVEL", 8),
    ("Z_MIN_LEVEL", -1),
    ("Z_MAX_LEVEL", 9),
    ("Z_DEFAULT_LEVEL", -1),
    ("BROTLI_OPERATION_PROCESS", 0),
    ("BROTLI_OPERATION_FLUSH", 1),
    ("BROTLI_OPERATION_FINISH", 2),
    ("BROTLI_OPERATION_EMIT_METADATA", 3),
    ("BROTLI_PARAM_MODE", 0),
    ("BROTLI_MODE_GENERIC", 0),
    ("BROTLI_MODE_TEXT", 1),
    ("BROTLI_MODE_FONT", 2),
    ("BROTLI_DEFAULT_MODE", 0),
    ("BROTLI_PARAM_QUALITY", 1),
    ("BROTLI_MIN_QUALITY", 0),
    ("BROTLI_MAX_QUALITY", 11),
    ("BROTLI_DEFAULT_QUALITY", 11),
    ("BROTLI_PARAM_LGWIN", 2),
    ("BROTLI_MIN_WINDOW_BITS", 10),
    ("BROTLI_MAX_WINDOW_BITS", 24),
    ("BROTLI_LARGE_MAX_WINDOW_BITS", 30),
    ("BROTLI_DEFAULT_WINDOW", 22),
    ("BROTLI_PARAM_LGBLOCK", 3),
    ("BROTLI_MIN_INPUT_BLOCK_BITS", 16),
    ("BROTLI_MAX_INPUT_BLOCK_BITS", 24),
    ("BROTLI_PARAM_DISABLE_LITERAL_CONTEXT_MODELING", 4),
    ("BROTLI_PARAM_SIZE_HINT", 5),
    ("BROTLI_PARAM_LARGE_WINDOW", 6),
    ("BROTLI_PARAM_NPOSTFIX", 7),
    ("BROTLI_PARAM_NDIRECT", 8),
    ("BROTLI_DECODER_RESULT_ERROR", 0),
    ("BROTLI_DECODER_RESULT_SUCCESS", 1),
    ("BROTLI_DECODER_RESULT_NEEDS_MORE_INPUT", 2),
    ("BROTLI_DECODER_RESULT_NEEDS_MORE_OUTPUT", 3),
    ("BROTLI_DECODER_PARAM_DISABLE_RING_BUFFER_REALLOCATION", 0),
    ("BROTLI_DECODER_PARAM_LARGE_WINDOW", 1),
    ("BROTLI_DECODER_NO_ERROR", 0),
    ("BROTLI_DECODER_SUCCESS", 1),
    ("BROTLI_DECODER_NEEDS_MORE_INPUT", 2),
    ("BROTLI_DECODER_NEEDS_MORE_OUTPUT", 3),
    ("BROTLI_DECODER_ERROR_FORMAT_EXUBERANT_NIBBLE", -1),
    ("BROTLI_DECODER_ERROR_FORMAT_RESERVED", -2),
    ("BROTLI_DECODER_ERROR_FORMAT_EXUBERANT_META_NIBBLE", -3),
    ("BROTLI_DECODER_ERROR_FORMAT_SIMPLE_HUFFMAN_ALPHABET", -4),
    ("BROTLI_DECODER_ERROR_FORMAT_SIMPLE_HUFFMAN_SAME", -5),
    ("BROTLI_DECODER_ERROR_FORMAT_CL_SPACE", -6),
    ("BROTLI_DECODER_ERROR_FORMAT_HUFFMAN_SPACE", -7),
    ("BROTLI_DECODER_ERROR_FORMAT_CONTEXT_MAP_REPEAT", -8),
    ("BROTLI_DECODER_ERROR_FORMAT_BLOCK_LENGTH_1", -9),
    ("BROTLI_DECODER_ERROR_FORMAT_BLOCK_LENGTH_2", -10),
    ("BROTLI_DECODER_ERROR_FORMAT_TRANSFORM", -11),
    ("BROTLI_DECODER_ERROR_FORMAT_DICTIONARY", -12),
    ("BROTLI_DECODER_ERROR_FORMAT_WINDOW_BITS", -13),
    ("BROTLI_DECODER_ERROR_FORMAT_PADDING_1", -14),
    ("BROTLI_DECODER_ERROR_FORMAT_PADDING_2", -15),
    ("BROTLI_DECODER_ERROR_FORMAT_DISTANCE", -16),
    ("BROTLI_DECODER_ERROR_DICTIONARY_NOT_SET", -19),
    ("BROTLI_DECODER_ERROR_INVALID_ARGUMENTS", -20),
    ("BROTLI_DECODER_ERROR_ALLOC_CONTEXT_MODES", -21),
    ("BROTLI_DECODER_ERROR_ALLOC_TREE_GROUPS", -22),
    ("BROTLI_DECODER_ERROR_ALLOC_CONTEXT_MAP", -25),
    ("BROTLI_DECODER_ERROR_ALLOC_RING_BUFFER_1", -26),
    ("BROTLI_DECODER_ERROR_ALLOC_RING_BUFFER_2", -27),
    ("BROTLI_DECODER_ERROR_ALLOC_BLOCK_TYPE_TREES", -30),
    ("BROTLI_DECODER_ERROR_UNREACHABLE", -31),
    ("ZSTD_e_continue", 0),
    ("ZSTD_e_flush", 1),
    ("ZSTD_e_end", 2),
    ("ZSTD_fast", 1),
    ("ZSTD_dfast", 2),
    ("ZSTD_greedy", 3),
    ("ZSTD_lazy", 4),
    ("ZSTD_lazy2", 5),
    ("ZSTD_btlazy2", 6),
    ("ZSTD_btopt", 7),
    ("ZSTD_btultra", 8),
    ("ZSTD_btultra2", 9),
    ("ZSTD_c_compressionLevel", 100),
    ("ZSTD_c_windowLog", 101),
    ("ZSTD_c_hashLog", 102),
    ("ZSTD_c_chainLog", 103),
    ("ZSTD_c_searchLog", 104),
    ("ZSTD_c_minMatch", 105),
    ("ZSTD_c_targetLength", 106),
    ("ZSTD_c_strategy", 107),
    ("ZSTD_c_enableLongDistanceMatching", 160),
    ("ZSTD_c_ldmHashLog", 161),
    ("ZSTD_c_ldmMinMatch", 162),
    ("ZSTD_c_ldmBucketSizeLog", 163),
    ("ZSTD_c_ldmHashRateLog", 164),
    ("ZSTD_c_contentSizeFlag", 200),
    ("ZSTD_c_checksumFlag", 201),
    ("ZSTD_c_dictIDFlag", 202),
    ("ZSTD_c_nbWorkers", 400),
    ("ZSTD_c_jobSize", 401),
    ("ZSTD_c_overlapLog", 402),
    ("ZSTD_d_windowLogMax", 100),
    ("ZSTD_CLEVEL_DEFAULT", 3),
    ("ZSTD_error_no_error", 0),
    ("ZSTD_error_GENERIC", 1),
    ("ZSTD_error_prefix_unknown", 10),
    ("ZSTD_error_version_unsupported", 12),
    ("ZSTD_error_frameParameter_unsupported", 14),
    ("ZSTD_error_frameParameter_windowTooLarge", 16),
    ("ZSTD_error_corruption_detected", 20),
    ("ZSTD_error_checksum_wrong", 22),
    ("ZSTD_error_literals_headerWrong", 24),
    ("ZSTD_error_dictionary_corrupted", 30),
    ("ZSTD_error_dictionary_wrong", 32),
    ("ZSTD_error_dictionaryCreation_failed", 34),
    ("ZSTD_error_parameter_unsupported", 40),
    ("ZSTD_error_parameter_combination_unsupported", 41),
    ("ZSTD_error_parameter_outOfBound", 42),
    ("ZSTD_error_tableLog_tooLarge", 44),
    ("ZSTD_error_maxSymbolValue_tooLarge", 46),
    ("ZSTD_error_maxSymbolValue_tooSmall", 48),
    ("ZSTD_error_stabilityCondition_notRespected", 50),
    ("ZSTD_error_stage_wrong", 60),
    ("ZSTD_error_init_missing", 62),
    ("ZSTD_error_memory_allocation", 64),
    ("ZSTD_error_workSpace_tooSmall", 66),
    ("ZSTD_error_dstSize_tooSmall", 70),
    ("ZSTD_error_srcSize_wrong", 72),
    ("ZSTD_error_dstBuffer_null", 74),
    ("ZSTD_error_noForwardProgress_destFull", 80),
    ("ZSTD_error_noForwardProgress_inputEmpty", 82),
];

/// src/trace_event_common.h TRACE_EVENT_PHASE_*: the phase characters.
const TRACE: &[(&str, i64)] = &[
    ("TRACE_EVENT_PHASE_BEGIN", b'B' as i64),
    ("TRACE_EVENT_PHASE_END", b'E' as i64),
    ("TRACE_EVENT_PHASE_COMPLETE", b'X' as i64),
    ("TRACE_EVENT_PHASE_INSTANT", b'I' as i64),
    ("TRACE_EVENT_PHASE_ASYNC_BEGIN", b'S' as i64),
    ("TRACE_EVENT_PHASE_ASYNC_STEP_INTO", b'T' as i64),
    ("TRACE_EVENT_PHASE_ASYNC_STEP_PAST", b'p' as i64),
    ("TRACE_EVENT_PHASE_ASYNC_END", b'F' as i64),
    ("TRACE_EVENT_PHASE_NESTABLE_ASYNC_BEGIN", b'b' as i64),
    ("TRACE_EVENT_PHASE_NESTABLE_ASYNC_END", b'e' as i64),
    ("TRACE_EVENT_PHASE_NESTABLE_ASYNC_INSTANT", b'n' as i64),
    ("TRACE_EVENT_PHASE_FLOW_BEGIN", b's' as i64),
    ("TRACE_EVENT_PHASE_FLOW_STEP", b't' as i64),
    ("TRACE_EVENT_PHASE_FLOW_END", b'f' as i64),
    ("TRACE_EVENT_PHASE_METADATA", b'M' as i64),
    ("TRACE_EVENT_PHASE_COUNTER", b'C' as i64),
    ("TRACE_EVENT_PHASE_SAMPLE", b'P' as i64),
    ("TRACE_EVENT_PHASE_CREATE_OBJECT", b'N' as i64),
    ("TRACE_EVENT_PHASE_SNAPSHOT_OBJECT", b'O' as i64),
    ("TRACE_EVENT_PHASE_DELETE_OBJECT", b'D' as i64),
    ("TRACE_EVENT_PHASE_MEMORY_DUMP", b'v' as i64),
    ("TRACE_EVENT_PHASE_MARK", b'R' as i64),
    ("TRACE_EVENT_PHASE_CLOCK_SYNC", b'c' as i64),
];

/// src/node_constants.h.
const INTERNAL: &[(&str, i64)] = &[
    ("EXTENSIONLESS_FORMAT_JAVASCRIPT", 0),
    ("EXTENSIONLESS_FORMAT_WASM", 1),
];
