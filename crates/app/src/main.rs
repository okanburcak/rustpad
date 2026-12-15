//! `rustpad`: opens the classic shell with a blank, focused document. Paths
//! given on the command line open in tabs.

use gtk::glib;
use gtk::prelude::*;

fn main() -> glib::ExitCode {
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--self-test")) {
        return rustpad_app::launch::self_test();
    }
    rustpad_app::launch::build_application().run()
}
