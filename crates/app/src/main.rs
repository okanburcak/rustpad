//! `rustpad`: opens the classic shell with a blank, focused document. Paths
//! given on the command line open in tabs.

use gtk::prelude::*;
use gtk::{gio, glib};
use rustpad_app::ports::{StatusKind, APP_ID};
use rustpad_app::shell::Shell;

fn main() -> glib::ExitCode {
    let app = gtk::Application::builder()
        .application_id(APP_ID)
        .flags(gio::ApplicationFlags::HANDLES_OPEN | gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.connect_activate(|app| open_window(app, &[]));
    app.connect_open(|app, files, _hint| open_window(app, files));
    app.run()
}

fn open_window(app: &gtk::Application, files: &[gio::File]) {
    // A plain window: the shell owns the `win` action group.
    let window = gtk::Window::builder().application(app).build();
    let shell = Shell::new(&window);
    shell.keep_alive();
    for file in files {
        match file.path() {
            // Errors are reported in the status area by `open_path`.
            Some(path) => {
                let _ = shell.open_path(&path);
            }
            None => shell.show_status(
                StatusKind::Error,
                format!("Only local files can be opened: {}", file.uri()),
            ),
        }
    }
    shell.present();
}
