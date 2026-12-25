//! Darwin's extended write generation is unavailable (zero) while a writable
//! mapping can dirty pages without a corresponding stat timestamp change.
use std::{
    ffi::{CString, c_char, c_int, c_ulong, c_void},
    os::unix::ffi::OsStrExt,
    path::Path,
};

#[repr(C)]
struct AttrList {
    count: u16,
    reserved: u16,
    common: u32,
    other: [u32; 4],
}

unsafe extern "C" {
    fn getattrlist(
        path: *const c_char,
        attrs: *mut AttrList,
        data: *mut c_void,
        size: usize,
        options: c_ulong,
    ) -> c_int;
}

pub(super) fn generation(path: &Path) -> Option<u32> {
    // sys/attr.h. Check the returned bitmap too: a filesystem may support
    // getattrlist without supplying this particular attribute.
    const ATTR_CMN_RETURNED_ATTRS: u32 = 0x8000_0000;
    const ATTR_CMN_GEN_COUNT: u32 = 0x0008_0000;
    const FSOPT_ATTR_CMN_EXTENDED: c_ulong = 0x20;
    let path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut attrs = AttrList {
        count: 5,
        reserved: 0,
        common: ATTR_CMN_RETURNED_ATTRS | ATTR_CMN_GEN_COUNT,
        other: [0; 4],
    };
    // A length, five returned attribute masks, and the generation.
    let mut data = [0u32; 7];
    let size = size_of_val(&data);
    // SAFETY: path is NUL-terminated, attrs has Darwin's attrlist layout,
    // and the output buffer is writable for exactly size bytes.
    let result = unsafe {
        getattrlist(
            path.as_ptr(),
            &mut attrs,
            data.as_mut_ptr().cast(),
            size,
            FSOPT_ATTR_CMN_EXTENDED,
        )
    };
    (result == 0 && data[0] as usize == size && data[1] & ATTR_CMN_GEN_COUNT != 0 && data[6] != 0)
        .then_some(data[6])
}
