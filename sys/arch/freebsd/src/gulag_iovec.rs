use std::ffi::CStr;

/// Encode the name/value pairs used by `jail_set` and `nmount`.
/// The resulting pointers are valid only while `values` and its buffers are
/// alive and unchanged. The kernel may write into value buffers, not names.
pub(crate) fn option_iovecs(values: &mut [(&'static CStr, Vec<u8>)]) -> Vec<libc::iovec> {
    let mut iov = Vec::with_capacity(values.len() * 2);
    for (name, value) in values {
        iov.push(libc::iovec {
            iov_base: name.as_ptr().cast_mut().cast(),
            iov_len: name.to_bytes_with_nul().len(),
        });
        iov.push(libc::iovec {
            iov_base: if value.is_empty() {
                std::ptr::null_mut()
            } else {
                value.as_mut_ptr().cast()
            },
            iov_len: value.len(),
        });
    }
    iov
}
