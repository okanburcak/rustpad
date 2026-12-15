//! `rustpad`: opens the classic shell with a blank, focused document. Paths
//! given on the command line open in tabs.

use gtk::glib;
use gtk::prelude::*;

fn main() -> glib::ExitCode {
    rustpad_app::launch::build_application().run()
}
