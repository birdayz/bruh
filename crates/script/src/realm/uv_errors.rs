//! libuv's error codes (include/uv.h UV_ERRNO_MAP, include/uv/errno.h): on
//! Unix a libuv error is the negated errno where the platform defines that
//! errno, and one of libuv's own negative codes where it does not.
//! `uv_err_name` and `uv_strerror` are what Node puts in an error's `code` and
//! `message` (Environment::CollectUVExceptionInfo).

/// `UV_<name>`, its code and its message, in UV_ERRNO_MAP's order.
macro_rules! uv_table {
    ($($(#[$cfg:meta])* $name:ident = $code:expr, $message:literal;)*) => {
        &[$($(#[$cfg])* (stringify!($name), $code, $message)),*]
    };
}

/// The code of a system errno (`UV__ERR`).
#[cfg(unix)]
macro_rules! sys {
    ($name:ident) => {
        -libc::$name
    };
}

#[cfg(unix)]
const MAP: &[(&str, i32, &str)] = uv_table! {
    E2BIG = sys!(E2BIG), "argument list too long";
    EACCES = sys!(EACCES), "permission denied";
    EADDRINUSE = sys!(EADDRINUSE), "address already in use";
    EADDRNOTAVAIL = sys!(EADDRNOTAVAIL), "address not available";
    EAFNOSUPPORT = sys!(EAFNOSUPPORT), "address family not supported";
    EAGAIN = sys!(EAGAIN), "resource temporarily unavailable";
    EAI_ADDRFAMILY = -3000, "address family not supported";
    EAI_AGAIN = -3001, "temporary failure";
    EAI_BADFLAGS = -3002, "bad ai_flags value";
    EAI_BADHINTS = -3013, "invalid value for hints";
    EAI_CANCELED = -3003, "request canceled";
    EAI_FAIL = -3004, "permanent failure";
    EAI_FAMILY = -3005, "ai_family not supported";
    EAI_MEMORY = -3006, "out of memory";
    EAI_NODATA = -3007, "no address";
    EAI_NONAME = -3008, "unknown node or service";
    EAI_OVERFLOW = -3009, "argument buffer overflow";
    EAI_PROTOCOL = -3014, "resolved protocol is unknown";
    EAI_SERVICE = -3010, "service not available for socket type";
    EAI_SOCKTYPE = -3011, "socket type not supported";
    EALREADY = sys!(EALREADY), "connection already in progress";
    EBADF = sys!(EBADF), "bad file descriptor";
    EBUSY = sys!(EBUSY), "resource busy or locked";
    ECANCELED = sys!(ECANCELED), "operation canceled";
    ECHARSET = -4080, "invalid Unicode character";
    ECONNABORTED = sys!(ECONNABORTED), "software caused connection abort";
    ECONNREFUSED = sys!(ECONNREFUSED), "connection refused";
    ECONNRESET = sys!(ECONNRESET), "connection reset by peer";
    EDESTADDRREQ = sys!(EDESTADDRREQ), "destination address required";
    EEXIST = sys!(EEXIST), "file already exists";
    EFAULT = sys!(EFAULT), "bad address in system call argument";
    EFBIG = sys!(EFBIG), "file too large";
    EHOSTUNREACH = sys!(EHOSTUNREACH), "host is unreachable";
    EINTR = sys!(EINTR), "interrupted system call";
    EINVAL = sys!(EINVAL), "invalid argument";
    EIO = sys!(EIO), "i/o error";
    EISCONN = sys!(EISCONN), "socket is already connected";
    EISDIR = sys!(EISDIR), "illegal operation on a directory";
    ELOOP = sys!(ELOOP), "too many symbolic links encountered";
    EMFILE = sys!(EMFILE), "too many open files";
    EMSGSIZE = sys!(EMSGSIZE), "message too long";
    ENAMETOOLONG = sys!(ENAMETOOLONG), "name too long";
    ENETDOWN = sys!(ENETDOWN), "network is down";
    ENETUNREACH = sys!(ENETUNREACH), "network is unreachable";
    ENFILE = sys!(ENFILE), "file table overflow";
    ENOBUFS = sys!(ENOBUFS), "no buffer space available";
    ENODEV = sys!(ENODEV), "no such device";
    ENOENT = sys!(ENOENT), "no such file or directory";
    ENOMEM = sys!(ENOMEM), "not enough memory";
    #[cfg(any(target_os = "linux", target_os = "android"))]
    ENONET = sys!(ENONET), "machine is not on the network";
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    ENONET = -4056, "machine is not on the network";
    ENOPROTOOPT = sys!(ENOPROTOOPT), "protocol not available";
    ENOSPC = sys!(ENOSPC), "no space left on device";
    ENOSYS = sys!(ENOSYS), "function not implemented";
    ENOTCONN = sys!(ENOTCONN), "socket is not connected";
    ENOTDIR = sys!(ENOTDIR), "not a directory";
    ENOTEMPTY = sys!(ENOTEMPTY), "directory not empty";
    ENOTSOCK = sys!(ENOTSOCK), "socket operation on non-socket";
    ENOTSUP = sys!(ENOTSUP), "operation not supported on socket";
    EOVERFLOW = sys!(EOVERFLOW), "value too large for defined data type";
    EPERM = sys!(EPERM), "operation not permitted";
    EPIPE = sys!(EPIPE), "broken pipe";
    EPROTO = sys!(EPROTO), "protocol error";
    EPROTONOSUPPORT = sys!(EPROTONOSUPPORT), "protocol not supported";
    EPROTOTYPE = sys!(EPROTOTYPE), "protocol wrong type for socket";
    ERANGE = sys!(ERANGE), "result too large";
    EROFS = sys!(EROFS), "read-only file system";
    ESHUTDOWN = sys!(ESHUTDOWN), "cannot send after transport endpoint shutdown";
    ESPIPE = sys!(ESPIPE), "invalid seek";
    ESRCH = sys!(ESRCH), "no such process";
    ETIMEDOUT = sys!(ETIMEDOUT), "connection timed out";
    ETXTBSY = sys!(ETXTBSY), "text file is busy";
    EXDEV = sys!(EXDEV), "cross-device link not permitted";
    UNKNOWN = -4094, "unknown error";
    EOF = -4095, "end of file";
    ENXIO = sys!(ENXIO), "no such device or address";
    EMLINK = sys!(EMLINK), "too many links";
    EHOSTDOWN = sys!(EHOSTDOWN), "host is down";
    #[cfg(any(target_os = "linux", target_os = "android"))]
    EREMOTEIO = sys!(EREMOTEIO), "remote I/O error";
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    EREMOTEIO = -4030, "remote I/O error";
    ENOTTY = sys!(ENOTTY), "inappropriate ioctl for device";
    #[cfg(any(target_vendor = "apple", target_os = "freebsd", target_os = "netbsd", target_os = "openbsd", target_os = "dragonfly"))]
    EFTYPE = sys!(EFTYPE), "inappropriate file type or format";
    #[cfg(not(any(target_vendor = "apple", target_os = "freebsd", target_os = "netbsd", target_os = "openbsd", target_os = "dragonfly")))]
    EFTYPE = -4028, "inappropriate file type or format";
    EILSEQ = sys!(EILSEQ), "illegal byte sequence";
    ESOCKTNOSUPPORT = sys!(ESOCKTNOSUPPORT), "socket type not supported";
    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    ENODATA = sys!(ENODATA), "no data available";
    #[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
    ENODATA = -4024, "no data available";
    #[cfg(any(target_os = "linux", target_os = "android"))]
    EUNATCH = sys!(EUNATCH), "protocol driver not attached";
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    EUNATCH = -4023, "protocol driver not attached";
    ENOEXEC = sys!(ENOEXEC), "exec format error";
};
#[cfg(not(unix))]
const MAP: &[(&str, i32, &str)] = &[];

/// Every `UV_<name>` with its code and message, for `internalBinding('uv')`.
pub(crate) fn table() -> Vec<(String, i32, String)> {
    MAP.iter()
        .map(|(name, code, message)| ((*name).to_owned(), *code, (*message).to_owned()))
        .collect()
}

/// `uv_err_name(code)`.
pub(crate) fn name(code: i32) -> String {
    match MAP.iter().find(|(_, c, _)| *c == code) {
        Some((name, _, _)) => (*name).to_string(),
        None => format!("Unknown system error {code}"),
    }
}

/// `uv_strerror(code)`.
pub(crate) fn message(code: i32) -> String {
    match MAP.iter().find(|(_, c, _)| *c == code) {
        Some((_, _, message)) => (*message).to_string(),
        None => format!("Unknown system error {code}"),
    }
}

/// `UV_<name>`, e.g. `code("EPERM")`.
pub(crate) fn code(name: String) -> Option<i32> {
    MAP.iter()
        .find(|(n, _, _)| *n == name)
        .map(|(_, code, _)| *code)
}

/// The libuv code of system errno `errno` (`uv_translate_sys_error`).
pub(crate) fn from_errno(errno: i32) -> i32 {
    if errno <= 0 { errno } else { -errno }
}

/// The libuv code of the last OS error.
pub(crate) fn last() -> i32 {
    from_errno(std::io::Error::last_os_error().raw_os_error().unwrap_or(0))
}
