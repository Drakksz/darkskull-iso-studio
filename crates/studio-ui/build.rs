fn main() {
    #[cfg(target_os = "windows")]
    {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/darkskull.ico");
        res.set("ProductName", "DarkSkull ISO Studio");
        res.set("FileDescription", "Windows 11 26H2 Dark Skull ISO/WIM/ESD Fast Editor & Builder");
        res.set("LegalCopyright", "Copyright (c) 2026 Drakksz (MIT)");
        res.set_manifest(
            r#"<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security>
      <requestedPrivileges>
        <requestedExecutionLevel level="requireAdministrator" uiAccess="false" />
      </requestedPrivileges>
    </security>
  </trustInfo>
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2</dpiAwareness>
    </windowsSettings>
  </application>
</assembly>"#,
        );
        println!("cargo:rerun-if-changed=assets/darkskull.ico");
        println!("cargo:rerun-if-changed=build.rs");
        if let Err(err) = res.compile() {
            panic!("Failed compiling Windows resources (assets/darkskull.ico): {err}");
        }
    }
}
