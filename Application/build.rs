// Embed resources/app.ico into the exe via a Windows resource script
// (winres compiles it with the Windows SDK resource compiler). This icon is
// shown by Explorer for the exe itself, in shortcuts and in the pinned
// taskbar. The runtime window/taskbar icon is set separately in main.rs
// (eframe ViewportBuilder::with_icon).
fn main() {
    let mut res = winres::WindowsResource::new();
    res.set_icon("resources/app.ico");
    res.compile().expect("failed to compile Windows resources (app.ico)");
}