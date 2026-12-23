//! Compiles one entry point of an HLSL file to a compiled shader object
//! (`.cso`), the way `fxc.exe /O3` does.
//!
//! `fxc.exe` is a thin program around `D3DCompile` of `d3dcompiler_47.dll`, and
//! so is this. Microsoft allows the library to be passed on; `fxc.exe` comes
//! only with the Windows SDK installer. This program has no other dependency,
//! so that it builds with nothing but the Rust toolchain. It runs on Windows
//! and under Wine, with the library beside it.
//!
//! Usage: `hlsl-compile <profile> <entry point> <output.cso> <input.hlsl>`,
//! for example `hlsl-compile vs_4_1 quad_vertex quad_vs.cso shaders.hlsl`.

#![cfg_attr(not(windows), allow(dead_code, unused_imports))]

use std::ffi::{CString, c_char, c_void};
use std::process::ExitCode;

/// `D3DCOMPILE_OPTIMIZATION_LEVEL3`, the `/O3` of `fxc.exe`.
const OPTIMIZATION_LEVEL3: u32 = 1 << 15;
/// `D3D_COMPILE_STANDARD_FILE_INCLUDE`: `#include` reads files beside the source.
const STANDARD_FILE_INCLUDE: *const c_void = 1 as *const c_void;

/// `ID3DBlob`: a block of bytes owned by the library.
#[repr(C)]
struct Blob {
    vtable: *const BlobVtable,
}

#[repr(C)]
struct BlobVtable {
    query_interface: usize,
    add_ref: usize,
    release: unsafe extern "system" fn(*mut Blob) -> u32,
    get_buffer_pointer: unsafe extern "system" fn(*mut Blob) -> *const u8,
    get_buffer_size: unsafe extern "system" fn(*mut Blob) -> usize,
}

#[cfg(windows)]
#[link(name = "d3dcompiler_47", kind = "raw-dylib")]
unsafe extern "system" {
    fn D3DCompile(
        source: *const c_void,
        source_len: usize,
        source_name: *const c_char,
        defines: *const c_void,
        include: *const c_void,
        entry_point: *const c_char,
        target: *const c_char,
        flags1: u32,
        flags2: u32,
        code: *mut *mut Blob,
        errors: *mut *mut Blob,
    ) -> i32;
}

/// Copies the bytes out of a blob and gives the blob back to the library.
///
/// # Safety
/// `blob` is null or a live `ID3DBlob` that nothing else uses afterwards.
unsafe fn take(blob: *mut Blob) -> Vec<u8> {
    if blob.is_null() {
        return Vec::new();
    }
    // SAFETY: the caller passes a live ID3DBlob; its table has these entries in this order.
    unsafe {
        let table = &*(*blob).vtable;
        let bytes = std::slice::from_raw_parts((table.get_buffer_pointer)(blob), (table.get_buffer_size)(blob)).to_vec();
        (table.release)(blob);
        bytes
    }
}

#[cfg(windows)]
fn compile(profile: &str, entry: &str, input: &str) -> Result<Vec<u8>, String> {
    let source = std::fs::read(input).map_err(|e| format!("cannot read {input}: {e}"))?;
    let text = |s: &str| CString::new(s).map_err(|_| format!("'{s}' contains a zero byte"));
    let (name, entry_c, profile_c) = (text(input)?, text(entry)?, text(profile)?);
    let mut code = std::ptr::null_mut();
    let mut errors = std::ptr::null_mut();
    // SAFETY: every pointer is valid for the call, the strings end in a zero
    // byte, and the two out-pointers receive null or a blob that `take` frees.
    let (status, code, errors) = unsafe {
        let status = D3DCompile(
            source.as_ptr().cast(),
            source.len(),
            name.as_ptr(),
            std::ptr::null(),
            STANDARD_FILE_INCLUDE,
            entry_c.as_ptr(),
            profile_c.as_ptr(),
            OPTIMIZATION_LEVEL3,
            0,
            &mut code,
            &mut errors,
        );
        (status, take(code), take(errors))
    };
    let messages = String::from_utf8_lossy(&errors);
    if status < 0 || code.is_empty() {
        return Err(format!("{entry} ({profile}) did not compile (0x{status:08x}):\n{messages}"));
    }
    if !messages.trim().is_empty() {
        eprintln!("{}", messages.trim_end());
    }
    Ok(code)
}

#[cfg(not(windows))]
fn compile(_: &str, _: &str, _: &str) -> Result<Vec<u8>, String> {
    Err("this program runs on Windows or under Wine only".into())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [profile, entry, output, input] = args.as_slice() else {
        eprintln!("usage: hlsl-compile <profile> <entry point> <output.cso> <input.hlsl>");
        return ExitCode::from(2);
    };
    let result =
        compile(profile, entry, input).and_then(|code| std::fs::write(output, code).map_err(|e| format!("cannot write {output}: {e}")));
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("error: {message}");
            ExitCode::FAILURE
        }
    }
}
