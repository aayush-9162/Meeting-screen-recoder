//! Embeds the icon and version details into the Windows executables, so they
//! show properly in Explorer, the taskbar, Task Manager and the installer.

fn main() {
    println!("cargo:rerun-if-changed=assets/meetrec.ico");
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var_os("CARGO_CFG_WINDOWS").is_none() {
        return;
    }
    let mut resource = winresource::WindowsResource::new();
    resource.set_icon("assets/meetrec.ico");
    resource.set("ProductName", "MeetRec");
    resource.set("FileDescription", "MeetRec");
    resource.set("InternalName", "MeetRec");
    resource.compile().expect("could not embed the icon and version details");
}