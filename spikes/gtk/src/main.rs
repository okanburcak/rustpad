use gtk::{glib, Orientation};
use sourceview5::{prelude::*, Buffer, View};
use std::{fs, time::Instant};

const SAMPLE: &str = "İzmir 12\nışık 34\nAnkara 56\n";
const MIB: usize = 1024 * 1024;

fn contents(b: &Buffer) -> String {
    b.text(&b.start_iter(), &b.end_iter(), true).to_string()
}

// GTK offsets count Unicode scalars. Skip rows too short for the requested range.
fn columns(s: &str, left: usize, right: usize) -> Vec<(i32, i32)> {
    let mut base = 0;
    let mut spans = Vec::new();
    for row in s.split('\n') {
        let n = row.chars().count();
        if left <= right && right <= n {
            spans.push(((base + left) as i32, (base + right) as i32));
        }
        base += n + 1;
    }
    spans
}

fn batch(b: &Buffer, spans: &[(i32, i32)], value: &str) {
    b.begin_user_action();
    for &(start, end) in spans.iter().rev() {
        let mut at = b.iter_at_offset(start);
        if start != end {
            b.delete(&mut at, &mut b.iter_at_offset(end));
        }
        b.insert(&mut at, value);
    }
    b.end_user_action();
}

fn replace_digits(b: &Buffer) {
    let re = regex::Regex::new(r"[0-9]+").unwrap();
    let s = contents(b);
    let spans: Vec<_> = re
        .find_iter(&s)
        .map(|m| {
            let start = s[..m.start()].chars().count() as i32;
            (start, start + m.len() as i32)
        })
        .collect();
    batch(b, &spans, "#");
}

fn fold(b: &Buffer, tag: &gtk::TextTag, hide: bool) {
    let start = b.iter_at_line(1).unwrap_or_else(|| b.end_iter());
    let end = b.iter_at_line(2).unwrap_or_else(|| b.end_iter());
    b.remove_tag(tag, &b.start_iter(), &b.end_iter());
    if hide {
        b.apply_tag(tag, &start, &end);
    }
}

fn action(bar: &gtk::Box, label: &str, b: &Buffer, f: impl Fn(&Buffer) + 'static) {
    let button = gtk::Button::with_label(label);
    let buffer = b.clone();
    button.connect_clicked(move |_| f(&buffer));
    bar.append(&button);
}

fn pane(b: &Buffer) -> (View, gtk::ScrolledWindow) {
    let view = View::with_buffer(b);
    view.set_monospace(true);
    view.set_show_line_numbers(true);
    view.set_wrap_mode(gtk::WrapMode::None);
    let scroll = gtk::ScrolledWindow::builder()
        .hexpand(true)
        .vexpand(true)
        .child(&view)
        .build();
    (view, scroll)
}

fn pump() {
    let context = glib::MainContext::default();
    for _ in 0..32 {
        if !context.iteration(false) {
            break;
        }
    }
}

fn rss_kib() -> u64 {
    fs::read_to_string("/proc/self/status")
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .parse()
        .unwrap()
}

fn json(bytes: usize) -> String {
    assert!(bytes >= 4);
    format!("[\"{}\"]", "x".repeat(bytes - 4))
}

fn measure(b: &Buffer, view: &View, name: &str, data: String) {
    let bytes = data.len();
    let start = Instant::now();
    b.set_text(&data);
    b.place_cursor(&b.start_iter());
    let load = start.elapsed();
    drop(data);
    pump();
    std::thread::sleep(std::time::Duration::from_millis(40));
    pump();
    assert_eq!(b.char_count() as usize, bytes); // ASCII fixtures
    let rss = rss_kib();
    let mut samples = Vec::new();
    for _ in 0..11 {
        let start = Instant::now();
        view.emit_by_name::<()>("insert-at-cursor", &[&"ş"]);
        samples.push(start.elapsed().as_micros());
        assert_eq!(b.char_count() as usize, bytes + 1);
        assert_eq!(b.start_iter().char(), 'ş');
        b.delete(&mut b.start_iter(), &mut b.iter_at_offset(1));
        b.place_cursor(&b.start_iter());
        pump();
    }
    samples.sort_unstable();
    println!(
        "{name} bytes={bytes} set_text_ms={:.3} rss_kib={rss} input_median_us={} input_max_us={}",
        load.as_secs_f64() * 1000.,
        samples[5],
        samples[10]
    );
}

fn probe(b: &Buffer, left: &View, right: &View, tag: &gtk::TextTag) {
    pump();
    assert!(left.is_mapped() && right.is_mapped());
    println!("baseline_rss_kib={}", rss_kib());
    fold(b, tag, true);
    assert_eq!(
        b.text(&b.start_iter(), &b.end_iter(), false).as_str(),
        "İzmir 12\nAnkara 56\n"
    );
    assert_eq!(contents(b), SAMPLE);
    fold(b, tag, false);
    assert_eq!(
        b.text(&b.start_iter(), &b.end_iter(), false).as_str(),
        SAMPLE
    );
    batch(b, &columns(SAMPLE, 0, 0)[..3], "•");
    assert_eq!(contents(b), "•İzmir 12\n•ışık 34\n•Ankara 56\n");
    b.undo();
    assert_eq!(contents(b), SAMPLE);
    batch(b, &columns(SAMPLE, 1, 3), "X");
    assert_eq!(contents(b), "İXir 12\nıXk 34\nAXara 56\n");
    b.undo();
    assert_eq!(contents(b), SAMPLE);
    replace_digits(b);
    assert_eq!(contents(b), "İzmir #\nışık #\nAnkara #\n");
    b.undo();
    assert_eq!(contents(b), SAMPLE);
    left.buffer().place_cursor(&b.iter_at_offset(2));
    assert_eq!(right.buffer().cursor_position(), 2);
    let saved = b.create_mark(None, &b.iter_at_offset(2), true);
    right.buffer().place_cursor(&b.end_iter());
    right.emit_by_name::<()>("insert-at-cursor", &[&"İıŞşĞğÜüÖöÇç"]);
    assert_eq!(contents(b), format!("{SAMPLE}İıŞşĞğÜüÖöÇç"));
    b.place_cursor(&b.iter_at_mark(&saved));
    assert_eq!(b.cursor_position(), 2);
    b.delete_mark(&saved);
    println!("fold, batch carets, column edit, undo, regex, shared cursor, saved mark and Turkish insertion passed");
    measure(b, left, "long_json", json(MIB));
    let row = json(1023) + "\n";
    for size in [10, 100] {
        measure(
            b,
            left,
            &format!("{size}MiB"),
            row.repeat(size * MIB / row.len()),
        );
        let a = left.vadjustment().unwrap();
        let c = right.vadjustment().unwrap();
        assert_ne!(a, c);
        let before = c.value();
        a.set_value(100.0);
        assert!(a.value() > 0.0);
        assert_eq!(before, c.value());
        a.set_value(0.0);
    }
}

fn main() {
    gtk::init().expect("GTK display required");
    let b = Buffer::new(None);
    b.set_enable_undo(true);
    b.set_highlight_syntax(false);
    b.set_text(SAMPLE);
    let tag = gtk::TextTag::builder().invisible(true).build();
    b.tag_table().add(&tag);
    let (left, a) = pane(&b);
    let (right, c) = pane(&b);
    let split = gtk::Paned::new(Orientation::Horizontal);
    split.set_start_child(Some(&a));
    split.set_end_child(Some(&c));
    split.set_position(480);
    let root = gtk::Box::new(Orientation::Vertical, 6);
    let bar = gtk::Box::new(Orientation::Horizontal, 4);
    root.append(&bar);
    root.append(&split);
    let toggle = gtk::ToggleButton::with_label("Fold row 2");
    let buffer = b.clone();
    let hidden = tag.clone();
    toggle.connect_toggled(move |button| fold(&buffer, &hidden, button.is_active()));
    bar.append(&toggle);
    action(&bar, "Prefix rows", &b, |b| {
        let text = contents(b);
        batch(b, &columns(text.trim_end_matches('\n'), 0, 0), "•");
    });
    action(&bar, "Columns 2–3 → X", &b, |b| {
        batch(b, &columns(&contents(b), 1, 3), "X")
    });
    action(&bar, "Digits → #", &b, replace_digits);
    action(&bar, "Undo", &b, |b| {
        if b.can_undo() {
            b.undo()
        }
    });
    action(&bar, "Reset", &b, move |b| {
        toggle.set_active(false);
        b.set_text(SAMPLE);
    });
    let window = gtk::Window::builder()
        .title("RustPad GTK spike")
        .default_width(960)
        .default_height(540)
        .child(&root)
        .build();
    let event_loop = glib::MainLoop::new(None, false);
    let quit = event_loop.clone();
    window.connect_close_request(move |_| {
        quit.quit();
        glib::Propagation::Proceed
    });
    window.present();
    left.grab_focus();
    if std::env::args().any(|arg| arg == "--probe") {
        probe(&b, &left, &right, &tag);
        window.close();
        println!("RUSTPAD_PROBE_OK");
    } else {
        event_loop.run();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn t002_columns_count_scalars_and_skip_short_rows() {
        assert_eq!(columns("İşç\nx\n😀ab", 1, 3), vec![(1, 3), (7, 9)]);
        assert_eq!(columns("ı\nş", 0, 0), vec![(0, 0), (2, 2)]);
    }
    #[test]
    fn t002_json_line_has_exact_byte_budget() {
        let line = json(MIB);
        assert_eq!(line.len(), MIB);
        assert!(line.starts_with("[\"") && line.ends_with("\"]") && !line.contains('\n'));
    }
}
