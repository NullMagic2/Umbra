use wxdragon::prelude::SystemOptions;

mod app;
mod dependency_tree;
mod format;
mod model;

fn main() {
    // wxDragon recommends disabling the Windows manifest check when an
    // application does not provide its own embedded manifest.
    SystemOptions::set_option_by_int("msw.no-manifest-check", 1);

    let _ = wxdragon::main(|_| {
        app::build();
    });
}
