//! Finite release probe. Use the same window, actions and file store as launch.
use crate::ports::{EditorEngine, Language};
use crate::shell::{Shell, Tab};
use gtk::{glib, prelude::*};
use sourceview5::prelude::BufferExt;
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::rc::Rc;

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> std::io::Result<Self> {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("rustpad-{}-{stamp}", std::process::id()));
        fs::create_dir(&path)?;
        Ok(Self(path))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn window() -> Rc<Shell> {
    let shell = super::main_window(&gtk::Window::new());
    shell.present();
    let context = glib::MainContext::default();
    for _ in 0..64 {
        if !context.iteration(false) {
            break;
        }
    }
    shell
}

fn styled(tab: &Tab, language: Language, token: &str) -> bool {
    let engine = tab.engine();
    let text = engine.text();
    let Some((prefix, _)) = text.split_once(token) else {
        return false;
    };
    let buffer = engine.buffer();
    let (start, end) = buffer.bounds();
    buffer.ensure_highlight(&start, &end);
    engine.language() == Some(language)
        && buffer
            .iter_at_offset(prefix.chars().count() as i32)
            .tags()
            .iter()
            .any(|tag| tag.foreground_rgba().is_some() || tag.weight() > 400)
}

fn respond(shell: &Shell, response: gtk::ResponseType) -> bool {
    let Some(dialog) = shell.prompt.borrow().clone() else {
        return false;
    };
    if dialog.transient_for().as_ref() != Some(shell.window()) || !dialog.is_visible() {
        return false;
    }
    dialog.response(response);
    shell.prompt.borrow().is_none()
}

fn selection(shell: &Shell, compact: &str, pretty: &str) -> bool {
    let tab = shell.new_tab();
    let engine = tab.engine();
    let input = format!("önce {compact} sonra");
    let expanded = format!("önce {pretty} sonra");
    engine.buffer().insert_at_cursor(&input);
    let start = "önce ".len();
    if engine.select(start..start + compact.len()).is_err() {
        return false;
    }
    let run = |action| shell.window().activate_action(action, None).is_ok();
    let before = engine.version();
    run("win.validate")
        && shell.status_label().text().starts_with("Valid ")
        && engine.version() == before
        && run("win.pretty-print")
        && engine.text() == expanded
        && run("win.minify")
        && engine.text() == input
        && run("win.undo")
        && engine.text() == expanded
        && run("win.undo")
        && engine.text() == input
        && engine.view().is_focus()
}

fn measure(shell: &Rc<Shell>, checks: &mut BTreeMap<&'static str, bool>) -> Result<(), String> {
    let scratch = Scratch::new().map_err(|e| e.to_string())?;
    let open = |name: &str, text: &str| {
        let path = scratch.0.join(name);
        fs::write(&path, text).map_err(|e| e.to_string())?;
        shell.open_path(&path)
    };
    let json = open("şehir.json", r#"{"İzmir":true}"#)?;
    checks.insert("json_highlight", styled(&json, Language::Json, "true"));
    let xml = open("örnek.xml", "<root/>")?;
    checks.insert("xml_highlight", styled(&xml, Language::Xml, "root"));
    checks.insert(
        "two_tabs",
        shell.tabs().len() == 2
            && json.id() != xml.id()
            && json.engine().text() == r#"{"İzmir":true}"#,
    );
    let rust = open("main.rs", "fn main() {}")?;
    checks.insert("rust_highlight", styled(&rust, Language::Rust, "fn"));
    checks.insert(
        "language_override",
        shell
            .window()
            .activate_action("win.set-language", Some(&"xml".to_variant()))
            .is_ok()
            && rust.engine().language() == Some(Language::Xml)
            && json.engine().language() == Some(Language::Json),
    );

    let turkish = open("çığ.txt", "İstanbul")?;
    let buffer = turkish.engine().buffer();
    buffer.insert(&mut buffer.end_iter(), " ışık");
    shell.close_current();
    checks.insert(
        "dirty_cancel",
        respond(shell, gtk::ResponseType::Cancel)
            && turkish.is_dirty()
            && shell.tabs().tab(turkish.id()).is_some()
            && turkish.engine().text() == "İstanbul ışık",
    );
    shell.save_current();
    shell.close_current();
    let reopened = shell.open_path(&scratch.0.join("çığ.txt"))?;
    checks.insert(
        "save_reopen",
        !turkish.is_dirty()
            && reopened.id() != turkish.id()
            && reopened.engine().text() == "İstanbul ışık",
    );

    let json_ok = selection(shell, "[1,2]", "[\n  1,\n  2\n]");
    let xml_ok = selection(shell, "<r><a/></r>", "<r>\n  <a/>\n</r>");
    checks.insert("selection_undo", json_ok && xml_ok);
    let tab = shell.new_tab();
    let engine = tab.engine();
    let mixed = "<p>Merhaba <b>dünya</b> !</p>";
    engine.load(mixed);
    checks.insert(
        "xml_mixed_content",
        ["pretty-print", "minify", "validate"].iter().all(|action| {
            shell.registry().dispatch(action)
                && !shell.status_label().has_css_class("error")
                && engine.text() == mixed
        }),
    );
    let invalid = "önce\n  {\"İ😀\": 1,}\nsonra";
    engine.load(invalid);
    engine.select(8..22).map_err(|e| e.to_string())?;
    let before = engine.version();
    checks.insert(
        "error_location",
        ["validate", "minify", "pretty-print"].iter().all(|action| {
            shell.registry().dispatch(action)
                && shell.status_label().text().contains("line 2, column 12:")
                && engine.version() == before
                && engine.text() == invalid
                && engine.view().is_focus()
        }),
    );
    Ok(())
}

pub fn self_test() -> glib::ExitCode {
    let mut checks = BTreeMap::from([
        ("json_highlight", false),
        ("xml_highlight", false),
        ("rust_highlight", false),
        ("language_override", false),
        ("selection_undo", false),
        ("xml_mixed_content", false),
        ("error_location", false),
        ("two_tabs", false),
        ("save_reopen", false),
        ("dirty_cancel", false),
    ]);
    let result = gtk::init().map_err(|e| e.to_string()).and_then(|_| {
        let shell = window();
        let result = measure(&shell, &mut checks);
        shell.window().destroy();
        result
    });
    let passed = result.is_ok() && checks.values().all(|ok| *ok);
    if let Err(error) = result {
        eprintln!("Self-test failed: {error}");
    }
    let fields = checks
        .iter()
        .map(|(key, value)| format!("\"{key}\":{value}"))
        .collect::<Vec<_>>();
    println!("{{{}}}", fields.join(","));
    if passed {
        glib::ExitCode::SUCCESS
    } else {
        glib::ExitCode::FAILURE
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ports::gtk_thread;
    use gtk::ResponseType;

    #[test]
    fn t025_real_window_commands_and_highlighting() {
        gtk_thread::run(|| {
            let shell = window();
            let mut checks = BTreeMap::new();
            measure(&shell, &mut checks).unwrap();
            shell.window().destroy();
            assert_eq!(checks.len(), 10);
            assert!(checks.values().all(|ok| *ok), "{checks:?}");
        });
    }

    #[test]
    fn t025_launch_and_save_before_quitting() {
        gtk_thread::run(|| {
            let dir = Scratch::new().unwrap();
            let path = dir.0.join("İstanbul test.json");
            fs::write(&path, "[1,2]\r\n").unwrap();
            let shell = window();
            super::super::open_into(
                &shell,
                &[
                    gtk::gio::File::for_path(dir.0.join("missing.json")),
                    gtk::gio::File::for_path(&path),
                ],
            );
            assert!(shell.status_label().text().contains("missing.json"));
            let tab = shell.current().unwrap();
            assert_eq!(tab.engine().language(), Some(Language::Json));
            shell
                .window()
                .activate_action("win.pretty-print", None)
                .unwrap();
            assert_eq!(tab.engine().text(), "[\r\n  1,\r\n  2\r\n]\r\n");
            shell.window().close();
            assert!(respond(&shell, ResponseType::Accept));
            assert!(!shell.window().is_visible());
            assert_eq!(fs::read_to_string(path).unwrap(), tab.engine().text());
        });
    }

    #[test]
    fn t025_save_all_partial_failure_and_quit_responses() {
        gtk_thread::run(|| {
            let dir = Scratch::new().unwrap();
            let shell = window();
            let clean = dir.0.join("clean.txt");
            let bad = dir.0.join("blocked.txt");
            let good = dir.0.join("good.txt");
            for path in [&clean, &bad, &good] {
                fs::write(path, "old").unwrap();
            }
            let untouched = shell.open_path(&clean).unwrap();
            let failed = shell.open_path(&bad).unwrap();
            let changed = shell.open_path(&good).unwrap();
            for tab in [&failed, &changed] {
                let b = tab.engine().buffer();
                b.insert(&mut b.end_iter(), " çığ");
            }
            fs::write(&clean, "external").unwrap();
            fs::remove_file(&bad).unwrap();
            fs::create_dir(&bad).unwrap();
            let action = |name| shell.window().activate_action(name, None).unwrap();
            action("win.save-all");
            assert!(shell.status_label().has_css_class("error"));
            assert!(shell.status_label().text().contains("blocked.txt"));
            assert!(failed.is_dirty() && !changed.is_dirty() && !untouched.is_dirty());
            assert_eq!(fs::read_to_string(&good).unwrap(), "old çığ");
            assert_eq!(fs::read_to_string(&clean).unwrap(), "external");
            action("win.quit");
            assert!(respond(&shell, ResponseType::Cancel));
            assert_eq!(shell.tabs().len(), 3);
            action("win.quit");
            assert!(respond(&shell, ResponseType::Accept));
            assert!(shell.window().is_visible() && failed.is_dirty());
            assert_eq!(shell.tabs().len(), 3);
            let page = shell.tabs().notebook().page_num(failed.page()).unwrap();
            shell.tabs().notebook().set_current_page(Some(page));
            action("win.close-tab");
            assert!(respond(&shell, ResponseType::Accept));
            assert_eq!(shell.current().unwrap().engine().text(), "old çığ");
            assert!(failed.is_dirty());
            fs::remove_dir(&bad).unwrap();
            action("win.close-tab");
            assert!(respond(&shell, ResponseType::Accept));
            assert!(shell.tabs().tab(failed.id()).is_none());
            assert_eq!(fs::read_to_string(&bad).unwrap(), "old çığ");
            assert_eq!(fs::read_to_string(&clean).unwrap(), "external");
            shell.new_tab().engine().buffer().insert_at_cursor("draft");
            action("win.quit");
            assert!(respond(&shell, ResponseType::Reject));
            assert!(!shell.window().is_visible());
        });
    }
}
