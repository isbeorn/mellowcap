use std::{env, fs, path::Path};
use windows::Win32::Graphics::Direct3D::{Fxc::*, ID3DBlob};
use windows::core::PCSTR;

fn main() {
    println!("cargo:rerun-if-changed=shaders");
    println!("cargo:rerun-if-changed=assets/icon.ico");
    println!("cargo:rerun-if-changed=build.rs");
    let mut res = winresource::WindowsResource::new();
    res.set_icon_with_id("assets/icon.ico", "1");
    res.set("FileDescription", "Mellowcap");
    res.set("ProductName", "Mellowcap");
    res.set_manifest(MANIFEST);
    res.compile().unwrap();
    let out = env::var("OUT_DIR").unwrap();
    for (file, entry, target) in [
        ("tonemap", "vs_main", "vs_5_0"),
        ("tonemap", "ps_rgb", "ps_5_0"),
        ("tonemap", "ps_luma", "ps_5_0"),
        ("tonemap", "ps_chroma", "ps_5_0"),
        ("tonemap", "cs_count", "cs_5_0"),
        ("tonemap", "cs_connect", "cs_5_0"),
        ("tonemap", "cs_spread", "cs_5_0"),
        ("tonemap", "cs_spread_diagonal", "cs_5_0"),
        ("tonemap", "cs_smooth", "cs_5_0"),
        ("samples", "cs_samples", "cs_5_0"),
    ] {
        let name = format!("{file}.hlsl\0");
        let src = fs::read(format!("shaders/{file}.hlsl")).unwrap();
        let entry_z = format!("{entry}\0");
        let target_z = format!("{target}\0");
        let (mut code, mut errors): (Option<ID3DBlob>, Option<ID3DBlob>) = (None, None);
        let result = unsafe {
            D3DCompile(
                src.as_ptr().cast(),
                src.len(),
                PCSTR(name.as_ptr()),
                None,
                None,
                PCSTR(entry_z.as_ptr()),
                PCSTR(target_z.as_ptr()),
                D3DCOMPILE_OPTIMIZATION_LEVEL3 | D3DCOMPILE_ENABLE_STRICTNESS,
                0,
                &mut code,
                Some(&mut errors),
            )
        };
        let bytes = |b: &ID3DBlob| unsafe {
            std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize()).to_vec()
        };
        if result.is_err() {
            let text = errors.map(|b| String::from_utf8_lossy(&bytes(&b)).into_owned());
            panic!("{entry}: {}", text.unwrap_or_default());
        }
        let code = code.unwrap();
        // The reflection data and statistics are only for tools.
        let strip = D3DCOMPILER_STRIP_REFLECTION_DATA.0 | D3DCOMPILER_STRIP_DEBUG_INFO.0 | D3DCOMPILER_STRIP_TEST_BLOBS.0;
        let code = unsafe { D3DStripShader(code.GetBufferPointer(), code.GetBufferSize(), strip as u32) }.unwrap();
        fs::write(Path::new(&out).join(format!("{entry}.cso")), bytes(&code)).unwrap();
    }
}

const MANIFEST: &str = r#"<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <dependency><dependentAssembly><assemblyIdentity type="win32" name="Microsoft.Windows.Common-Controls" version="6.0.0.0" processorArchitecture="*" publicKeyToken="6595b64144ccf1df" language="*"/></dependentAssembly></dependency>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1"><application><supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}"/></application></compatibility>
  <application xmlns="urn:schemas-microsoft-com:asm.v3"><windowsSettings><dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2</dpiAwareness><activeCodePage xmlns="http://schemas.microsoft.com/SMI/2019/WindowsSettings">UTF-8</activeCodePage></windowsSettings></application>
</assembly>"#;
