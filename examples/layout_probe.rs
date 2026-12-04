//! Minimal layout probe: does a plain root layout fill the window?
//!
//! `cargo run --offline --example layout_probe` opens a window with a single
//! coloured bar. If the bar spans the full width after resizing, the Slint
//! backend is fine and a layout problem lives in `ui/main.slint`; if it does not,
//! the backend itself does not stretch the root element.

slint::slint! {
    #[edition = "1.19"]
    export component Probe inherits Window {
        title: "layout probe";
        preferred-width: 800px;
        preferred-height: 400px;
        background: #202020;

        VerticalLayout {
            Rectangle { height: 40px; background: #ff0000; }
            Rectangle { vertical-stretch: 1; background: transparent;
                Text { text: "probe"; color: #ffffff; }
            }
        }
    }
}

fn main() {
    let window = Probe::new().expect("probe window");
    window.run().expect("event loop");
}
