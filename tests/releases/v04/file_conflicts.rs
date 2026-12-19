use super::*;

#[test]
fn t066_live_rename_keep_local_preserves_target() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("rename-keep");
        let (window, shell) = live_shell(&scratch.path("profile"));
        let prior = scratch.write("old.txt", b"before\n");
        let renamed = scratch.path("new.txt");
        let tab = shell.open_path(&prior).unwrap();
        append_text(&tab, "dirty text\n");
        fs::rename(&prior, &renamed).unwrap();
        let modes = shell.file_modes().unwrap();
        modes.poll_watchers(&shell);
        assert!(modes.has_prompt(tab.id()));
        modes.resolve_conflict(tab.id(), ConflictChoice::KeepLocal);
        assert_eq!(tab.path().as_deref(), Some(renamed.as_path()));
        assert_eq!(tab.watcher().unwrap().path(), renamed);
        assert_eq!(tab.engine().text(), "before\ndirty text\n");
        assert!(tab.is_dirty() && tab.engine().buffer().can_undo());
        assert!(shell.save_tab(&tab, None));
        assert!(!prior.exists());
        assert_eq!(fs::read(&renamed).unwrap(), b"before\ndirty text\n");
        window.destroy();
    });
}

#[test]
fn t066_live_unreadable_rename_keep_local_rebinds_and_saves_new_path() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("unreadable-rename-keep");
        let (window, shell) = live_shell(&scratch.path("profile"));
        let prior = scratch.write("old.txt", b"base\n");
        let renamed = scratch.path("new.txt");
        let tab = shell.open_path(&prior).unwrap();
        append_text(&tab, "local\n");
        fs::rename(&prior, &renamed).unwrap();
        // Overwrite in place so the watcher still recognizes the old file's
        // identity under the new name, but the new path cannot be decoded.
        fs::write(&renamed, b"bad\xFF\n").unwrap();
        let modes = shell.file_modes().unwrap();
        modes.poll_watchers(&shell);
        assert!(modes.has_prompt(tab.id()), "rename conflict prompt shown");
        let dialog = modes.prompt_dialog(tab.id()).expect("conflict dialog");
        assert!(!dialog.reload_button().is_sensitive());
        assert!(dialog.detail_text().contains("could not be read"));
        assert!(shell.conflict_manager().pending(tab.id()).is_some());

        modes.resolve_conflict(tab.id(), ConflictChoice::KeepLocal);
        assert_eq!(tab.path().as_deref(), Some(renamed.as_path()));
        assert_eq!(tab.watcher().unwrap().path(), renamed);
        assert!(!prior.exists());
        assert_eq!(tab.engine().text(), "base\nlocal\n");
        assert!(tab.is_dirty());
        assert!(!modes.has_prompt(tab.id()));
        assert!(
            shell
                .conflict_manager()
                .baseline(tab.id())
                .is_none_or(|baseline| baseline.path == renamed),
            "the old path baseline is not retained after the rename"
        );

        assert!(
            shell.save_tab(&tab, None),
            "status: {}",
            shell.status_label().text()
        );
        assert!(!prior.exists(), "the old filename must not be recreated");
        assert_eq!(fs::read(&renamed).unwrap(), b"base\nlocal\n");
        assert!(!tab.is_dirty());
        window.destroy();
        drop(shell);
    });
}

#[test]
fn t066_live_keep_local_deleted_file_blocks_recreated_target() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("delete-recreate-save");
        let (window, shell) = live_shell(&scratch.path("profile"));
        let path = scratch.write("doc.txt", b"base\n");
        let tab = shell.open_path(&path).unwrap();
        append_text(&tab, "local\n");
        let modes = shell.file_modes().unwrap();
        fs::remove_file(&path).unwrap();
        modes.poll_watchers(&shell);
        assert!(modes.has_prompt(tab.id()));
        modes.resolve_conflict(tab.id(), ConflictChoice::KeepLocal);
        assert!(!path.exists());
        assert_eq!(tab.engine().text(), "base\nlocal\n");

        // Another program recreates the path before Save.
        fs::write(&path, b"external\n").unwrap();
        assert!(!shell.save_tab(&tab, None));
        assert_eq!(fs::read(&path).unwrap(), b"external\n");
        assert_eq!(tab.engine().text(), "base\nlocal\n");

        // Polling discovers the recreated file and opens a conflict prompt;
        // Save while that prompt is open must still be blocked and keep it.
        modes.poll_watchers(&shell);
        assert!(modes.has_prompt(tab.id()));
        assert!(!shell.save_tab(&tab, None));
        assert_eq!(fs::read(&path).unwrap(), b"external\n");
        assert!(modes.has_prompt(tab.id()));

        // Only after a deliberate Keep Local may Save replace that version.
        modes.resolve_conflict(tab.id(), ConflictChoice::KeepLocal);
        assert!(
            shell.save_tab(&tab, None),
            "status: {}",
            shell.status_label().text()
        );
        assert_eq!(fs::read(&path).unwrap(), b"base\nlocal\n");
        window.destroy();
        drop(shell);
    });
}

#[test]
fn t066_live_clean_watcher_reloads_utf8_bom_changes() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("clean-bom-watch");
        let (window, shell) = live_shell(&scratch.path("profile"));
        let modes = shell.file_modes().unwrap();

        // Auto-detected UTF-8 tab gains a BOM externally: the clean reload
        // strips the BOM and adopts UTF-8 with BOM so a later edit saves.
        let plain = scratch.write("plain.txt", b"abc\n");
        let plain_tab = shell.open_path(&plain).unwrap();
        assert_eq!(plain_tab.document_encoding().decoded_as(), TextEncoding::Utf8);
        fs::write(&plain, b"\xEF\xBB\xBFabc\n").unwrap();
        modes.poll_watchers(&shell);
        assert_eq!(plain_tab.engine().text(), "abc\n");
        assert!(!plain_tab.engine().text().starts_with('\u{FEFF}'));
        assert_eq!(
            plain_tab.document_encoding().decoded_as(),
            TextEncoding::Utf8Bom
        );
        assert_eq!(
            plain_tab.document_encoding().save_encoding(),
            TextEncoding::Utf8Bom
        );
        assert!(!plain_tab.is_dirty());
        append_text(&plain_tab, "edited\n");
        assert!(
            shell.save_tab(&plain_tab, None),
            "status: {}",
            shell.status_label().text()
        );
        assert_eq!(
            fs::read(&plain).unwrap(),
            b"\xEF\xBB\xBFabc\nedited\n"
        );

        // Auto-detected UTF-8-with-BOM tab loses its BOM externally: the
        // clean reload succeeds as plain UTF-8 instead of becoming unreadable.
        let bom = scratch.write("bom.txt", b"\xEF\xBB\xBFabc\n");
        let bom_tab = shell.open_path(&bom).unwrap();
        assert_eq!(
            bom_tab.document_encoding().decoded_as(),
            TextEncoding::Utf8Bom
        );
        fs::write(&bom, b"abc\n").unwrap();
        modes.poll_watchers(&shell);
        assert_eq!(bom_tab.engine().text(), "abc\n");
        assert!(!modes.has_prompt(bom_tab.id()));
        assert_eq!(bom_tab.document_encoding().decoded_as(), TextEncoding::Utf8);
        assert_eq!(bom_tab.document_encoding().save_encoding(), TextEncoding::Utf8);
        assert!(!bom_tab.is_dirty());
        append_text(&bom_tab, "edited\n");
        assert!(
            shell.save_tab(&bom_tab, None),
            "status: {}",
            shell.status_label().text()
        );
        assert_eq!(fs::read(&bom).unwrap(), b"abc\nedited\n");
        window.destroy();
        drop(shell);
    });
}

#[test]
fn t066_live_reload_removes_discarded_draft() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("conflict-reload");
        let (window, shell) = live_shell(&scratch.path("profile"));
        let path = scratch.write("before.txt", b"before\n");
        let tab = shell.open_path(&path).unwrap();
        append_text(&tab, "unsaved before disk reload\n");
        let runtime = shell.session().unwrap();
        runtime.submit_journal(&tab);
        runtime.flush(shell.tabs()).unwrap();
        assert_eq!(runtime.journal().recover().unwrap().drafts.len(), 1);
        append_text(&tab, "another pending edit\n");
        runtime.submit_journal(&tab);
        fs::write(&path, "external\n").unwrap();
        let modes = shell.file_modes().unwrap();
        modes.poll_watchers(&shell);
        assert!(modes.has_prompt(tab.id()));
        modes.resolve_conflict(tab.id(), ConflictChoice::ReloadDisk);
        assert_eq!(tab.engine().text(), "external\n");
        assert!(!tab.is_dirty());
        runtime.flush(shell.tabs()).unwrap();
        assert!(runtime.journal().recover().unwrap().drafts.is_empty());
        assert!(tab.draft_id().is_none());
        assert_eq!(fs::read(&path).unwrap(), b"external\n");

        // Edits made after the deliberate reload are protected again: the
        // quit-time flush queues them itself (no explicit submit) and the
        // journal accepts the newer revision for the same tab identity.
        append_text(&tab, "IMPORTANT\n");
        assert!(tab.is_dirty());
        runtime.flush(shell.tabs()).unwrap();
        let recovery = runtime.journal().recover().unwrap();
        assert_eq!(recovery.drafts.len(), 1);
        assert_eq!(recovery.drafts[0].snapshot.text, "external\nIMPORTANT\n");
        assert!(runtime.unprotected_tabs(shell.tabs()).is_empty());
        // Closing therefore needs no prompt; the text is recoverable.
        window.close();
        pump();
        assert!(!shell.has_save_prompt());
        assert_eq!(fs::read(&path).unwrap(), b"external\n");
        window.destroy();
    });
}

#[test]
fn t066_live_close_prompts_when_journal_cannot_protect_edits() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("close-unprotected");
        let (window, shell) = live_shell(&scratch.path("profile"));
        let path = scratch.write("doc.txt", b"base\n");
        let tab = shell.open_path(&path).unwrap();
        let runtime = shell.session().unwrap();
        runtime
            .journal()
            .set_write_fault(Some(rustpad_session::journal::WriteFault {
                after_bytes: 0,
                disk_full: false,
                times: 1_000,
            }));
        // The keystroke and the close request arrive in the same batch: the
        // idle journal callback has not run yet.
        append_text(&tab, "only in memory\n");
        window.close();
        assert!(
            shell.has_save_prompt(),
            "closing with unprotected dirty text must ask before discarding"
        );
        assert!(window.is_visible());
        assert_eq!(tab.engine().text(), "base\nonly in memory\n");
        assert_eq!(runtime.unprotected_tabs(shell.tabs()).len(), 1);
        assert!(shell.status_label().text().contains("could not be protected"));
        assert_eq!(fs::read(&path).unwrap(), b"base\n");
        runtime.journal().set_write_fault(None);
        window.destroy();
    });
}

#[test]
fn t066_live_reload_uses_captured_disk_version_as_baseline() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("reload-baseline");
        let (window, shell) = live_shell(&scratch.path("profile"));
        let path = scratch.write("race.txt", b"original\n");
        let tab = shell.open_path(&path).unwrap();
        append_text(&tab, "local\n");
        fs::write(&path, b"external one\n").unwrap();
        let modes = shell.file_modes().unwrap();
        modes.poll_watchers(&shell);
        assert!(modes.has_prompt(tab.id()));

        // Another external write lands after the conflict captured its disk
        // version, before the user chooses Reload Disk.
        fs::write(&path, b"external two\n").unwrap();
        modes.resolve_conflict(tab.id(), ConflictChoice::ReloadDisk);
        assert_eq!(
            tab.engine().text(),
            "external one\n",
            "reload uses the retained disk version, not a fresh read"
        );

        // The save baseline was derived from the loaded text, so the later
        // external write is still blocked instead of silently overwritten.
        assert!(!shell.save_tab(&tab, None));
        assert_eq!(fs::read(&path).unwrap(), b"external two\n");
        assert!(
            shell.status_label().text().contains("changed on disk"),
            "status: {}",
            shell.status_label().text()
        );
        window.destroy();
    });
}

#[test]
fn t066_live_save_as_rechecks_target_during_conflict() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("save-as-conflict");
        let (window, shell) = live_shell(&scratch.path("profile"));
        let path = scratch.write("conflict-save-as.txt", b"base\n");
        let tab = shell.open_path(&path).unwrap();
        append_text(&tab, "local\n");
        fs::write(&path, b"external\n").unwrap();
        let modes = shell.file_modes().unwrap();
        modes.poll_watchers(&shell);
        assert!(modes.has_prompt(tab.id()));
        modes.resolve_conflict(tab.id(), ConflictChoice::Cancel);
        assert!(shell.conflict_manager().pending(tab.id()).is_some());

        // Save As to the tab's own pending-conflict path must not capture the
        // external bytes as a fresh baseline and overwrite them.
        assert!(!shell.save_tab(&tab, Some(&path)));
        assert_eq!(fs::read(&path).unwrap(), b"external\n");
        assert!(
            shell.status_label().text().contains("changed on disk"),
            "status: {}",
            shell.status_label().text()
        );
        assert!(shell.conflict_manager().pending(tab.id()).is_some());

        // A target whose expected state was captured before it appeared is
        // still blocked at the real shell save path.
        let appeared = scratch.path("appeared-after-capture.txt");
        let expectation = WriteExpectation::capture(shell.store().as_ref(), &appeared).unwrap();
        assert_eq!(expectation, WriteExpectation::Absent);
        fs::write(&appeared, b"appeared externally\n").unwrap();
        assert!(!shell.save_tab_with_expectation(&tab, Some(&appeared), Some(expectation)));
        assert_eq!(
            fs::read(&appeared).unwrap(),
            b"appeared externally\n",
            "appeared target is not overwritten"
        );
        window.destroy();
    });
}

#[test]
fn t066_live_save_as_replaces_existing_windows1254_target() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("save-as-1254");
        let (window, shell) = live_shell(&scratch.path("profile"));
        let old_bytes: &[u8] = b"eski \xFE\n"; // Windows-1254, not UTF-8.

        // UTF-8 tab replacing an existing Windows-1254 file. The chooser
        // observation is `WriteExpectation::capture`, which must succeed.
        let utf8_target = scratch.write("old1254.txt", old_bytes);
        let utf8_tab = shell.new_tab();
        append_text(&utf8_tab, "yeni ş\n");
        let observed = WriteExpectation::capture(shell.store().as_ref(), &utf8_target)
            .expect("an existing non-UTF-8 target can be captured");
        assert_eq!(observed, WriteExpectation::ExactBytes(old_bytes.to_vec()));
        assert!(
            shell.save_tab_with_expectation(&utf8_tab, Some(&utf8_target), Some(observed)),
            "status: {}",
            shell.status_label().text()
        );
        assert_eq!(fs::read(&utf8_target).unwrap(), "yeni ş\n".as_bytes());
        assert_eq!(utf8_tab.path().as_deref(), Some(utf8_target.as_path()));
        assert!(!utf8_tab.is_dirty());
        assert!(shell.conflict_manager().pending(utf8_tab.id()).is_none());

        // Windows-1254 tab re-exported over an earlier Windows-1254 copy.
        let source_text = "İzmir ışık\n";
        let source = scratch.write(
            "source1254.txt",
            TextEncoding::Windows1254.encode_checked(source_text).unwrap(),
        );
        let tr_tab = shell
            .open_path_with_encoding(&source, Some(TextEncoding::Windows1254))
            .unwrap();
        append_text(&tr_tab, "ğ\n");
        let tr_target = scratch.write("export1254.txt", old_bytes);
        let observed = WriteExpectation::capture(shell.store().as_ref(), &tr_target).unwrap();
        assert!(
            shell.save_tab_with_expectation(&tr_tab, Some(&tr_target), Some(observed)),
            "status: {}",
            shell.status_label().text()
        );
        assert_eq!(
            fs::read(&tr_target).unwrap(),
            TextEncoding::Windows1254
                .encode_checked("İzmir ışık\nğ\n")
                .unwrap()
        );
        assert_eq!(
            fs::read(&source).unwrap(),
            TextEncoding::Windows1254.encode_checked(source_text).unwrap(),
            "the source file is untouched by Save As"
        );
        assert_eq!(tr_tab.path().as_deref(), Some(tr_target.as_path()));
        assert_eq!(
            tr_tab.document_encoding().save_encoding(),
            TextEncoding::Windows1254
        );

        // A target that changes while the chooser is open is still blocked,
        // but the conflict belongs to the target: no Reload, no rebinding,
        // and the tab's own file keeps reloading automatically.
        let own = scratch.write("mine.txt", b"mine\n");
        let tab = shell.open_path(&own).unwrap();
        append_text(&tab, "draft\n");
        let raced = scratch.write("raced1254.txt", old_bytes);
        let observed = WriteExpectation::capture(shell.store().as_ref(), &raced).unwrap();
        fs::write(&raced, b"degisti \xFD\n").unwrap();
        assert!(!shell.save_tab_with_expectation(&tab, Some(&raced), Some(observed)));
        assert_eq!(fs::read(&raced).unwrap(), b"degisti \xFD\n");
        assert!(shell.status_label().text().contains("changed on disk"));
        assert!(shell.conflict_manager().is_save_as_conflict(tab.id()));
        let modes = shell.file_modes().unwrap();
        assert!(modes.has_prompt(tab.id()));

        modes.resolve_conflict(tab.id(), ConflictChoice::ReloadDisk);
        assert_eq!(tab.engine().text(), "mine\ndraft\n", "target never loaded");
        assert!(tab.is_dirty() && tab.engine().buffer().can_undo());
        assert_eq!(tab.path().as_deref(), Some(own.as_path()));

        modes.resolve_conflict(tab.id(), ConflictChoice::KeepLocal);
        assert!(!modes.has_prompt(tab.id()));
        assert!(shell.conflict_manager().pending(tab.id()).is_none());
        assert_eq!(tab.path().as_deref(), Some(own.as_path()), "not rebound");
        assert_eq!(tab.engine().text(), "mine\ndraft\n");
        assert!(tab.is_dirty());

        // Saving to its own file still works with the untouched baseline.
        assert!(shell.save_tab(&tab, None), "status: {}", shell.status_label().text());
        assert_eq!(fs::read(&own).unwrap(), b"mine\ndraft\n");

        // Choosing Save As again over the changed target replaces it.
        let observed = WriteExpectation::capture(shell.store().as_ref(), &raced).unwrap();
        let other = shell.new_tab();
        append_text(&other, "ikinci\n");
        assert!(shell.save_tab_with_expectation(&other, Some(&raced), Some(observed)));
        assert_eq!(fs::read(&raced).unwrap(), b"ikinci\n");

        // A pending Save As conflict does not stop a clean external change to
        // the tab's own file from reloading automatically.
        let blocked_target = scratch.write("blocked1254.txt", old_bytes);
        let observed =
            WriteExpectation::capture(shell.store().as_ref(), &blocked_target).unwrap();
        fs::write(&blocked_target, b"yine \xFD\n").unwrap();
        assert!(!shell.save_tab_with_expectation(&tab, Some(&blocked_target), Some(observed)));
        assert!(shell.conflict_manager().is_save_as_conflict(tab.id()));
        fs::write(&own, b"external rewrite\n").unwrap();
        wait_until("own file reloads despite Save As conflict", || {
            modes.poll_watchers(&shell);
            tab.engine().text() == "external rewrite\n"
        });
        assert!(!tab.is_dirty());
        assert!(!modes.has_prompt(tab.id()));
        assert!(shell.conflict_manager().pending(tab.id()).is_none());
        window.destroy();
    });
}

#[test]
fn t066_live_split_focus_stays_in_visible_pane() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("split-focus");
        let (window, shell) = live_shell(&scratch.path("profile"));
        let path = scratch.write("focus.txt", b"one\ntwo\n");
        let tab = shell.open_path(&path).unwrap();
        window
            .activate_action("win.split-horizontal", None)
            .unwrap();
        pump();
        wait_until("split pane receives focus", || tab.has_editor_focus());
        let workspace = tab.split_workspace().expect("split workspace");
        assert!(
            workspace.panes().iter().any(|pane| pane.is_focused()),
            "one visible split pane must have keyboard focus"
        );
        assert!(
            !tab.engine().view().is_focus(),
            "the detached original view is not the focus target"
        );

        // Focusing the hidden original engine must not win over the visible
        // focused pane when focus is restored.
        tab.engine().focus();
        shell.focus_editor();
        pump();
        wait_until("focus returns to visible pane", || tab.has_editor_focus());
        assert!(!tab.engine().view().is_focus());

        // Switching tabs and back keeps focus on a visible split pane.
        shell.registry().dispatch("new-tab");
        pump();
        shell.show_tab(&tab);
        pump();
        wait_until("focus returns after tab switch", || tab.has_editor_focus());
        assert!(!tab.engine().view().is_focus());
        window.destroy();
    });
}

#[test]
fn t066_live_recents_and_reopen_closed_are_reachable() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("recents-menu");
        let (window, shell) = live_shell(&scratch.path("profile"));
        let path = scratch.write("recent.txt", b"recent text\n");
        let tab = shell.open_path(&path).unwrap();
        pump();
        assert_eq!(shell.current().unwrap().id(), tab.id());

        let collect = || {
            let mut entries = Vec::new();
            collect_menu_entries(shell.menu_model().upcast_ref(), &mut entries);
            entries
        };
        let entries = collect();
        let has = |action: &str| entries.iter().any(|(item, _, _)| item == action);
        for action in [
            "win.reopen-closed",
            "win.clear-recents",
            "win.remove-missing-recents",
            "win.recent-file-0",
        ] {
            assert!(has(action), "missing recent menu entry {action}");
        }

        shell.close_current();
        pump();
        assert!(
            !shell
                .tabs()
                .tabs()
                .iter()
                .any(|open| open.path().as_deref() == Some(path.as_path())),
            "clean tab was closed"
        );
        assert!(
            press(&shell, "<Control><Shift>t"),
            "Ctrl+Shift+T shortcut is registered"
        );
        pump();
        let reopened = tab_with_path(&shell, &path).expect("Reopen Closed reopens the file");
        assert_eq!(reopened.engine().text(), "recent text\n");

        window
            .activate_action("win.clear-recents", None)
            .unwrap();
        pump();
        assert!(shell.recents().unwrap().entries().is_empty());
        let after = collect();
        assert!(
            !after
                .iter()
                .any(|(item, _, _)| item == "win.recent-file-0"),
            "Open Recent menu reflects the cleared list"
        );
        window.destroy();
    });
}

#[test]
fn t066_live_windows1254_external_change_clean_and_dirty() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("cp1254-watch");
        let profile = scratch.path("profile");
        let (window, shell) = live_shell(&profile);
        let first = "İzmir ışık\n";
        let first_bytes = TextEncoding::Windows1254.encode_checked(first).unwrap();
        let path = scratch.write("tr.txt", &first_bytes);
        let tab = shell
            .open_path_with_encoding(&path, Some(TextEncoding::Windows1254))
            .unwrap();
        assert_eq!(tab.engine().text(), first);
        let modes = shell.file_modes().unwrap();

        // Clean external rewrite to ASCII: reload keeps the tab's explicit
        // Windows-1254 encoding instead of silently switching to UTF-8.
        fs::write(&path, b"abc\n").unwrap();
        modes.poll_watchers(&shell);
        assert_eq!(tab.engine().text(), "abc\n");
        assert!(!tab.is_dirty());
        assert_eq!(
            tab.document_encoding().decoded_as(),
            TextEncoding::Windows1254
        );
        assert_eq!(
            tab.document_encoding().save_encoding(),
            TextEncoding::Windows1254
        );
        append_text(&tab, "ğ\n");
        shell.save_current();
        let saved_ascii = TextEncoding::Windows1254.encode_checked("abc\nğ\n").unwrap();
        assert_eq!(fs::read(&path).unwrap(), saved_ascii);
        assert!(!tab.is_dirty());
        assert_eq!(
            tab.document_encoding().decoded_as(),
            TextEncoding::Windows1254
        );
        let runtime = shell.session().unwrap();
        runtime.flush(shell.tabs()).unwrap();
        let state = StateStore::open(&profile).unwrap().load();
        assert!(
            state.state.tabs.iter().any(|saved| {
                saved.path.as_deref() == Some(path.as_path())
                    && saved.encoding.as_deref() == Some("windows-1254")
            }),
            "clean reload keeps the explicit encoding in session state: {:?}",
            state.state.tabs
        );

        // Dirty external edit in Windows-1254 is decoded with the tab's codec,
        // not rejected as invalid UTF-8.
        let external_add = TextEncoding::Windows1254
            .encode_checked("dışarı\n")
            .unwrap();
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(&external_add).unwrap();
        file.sync_all().unwrap();
        drop(file);
        let expected_external = "abc\nğ\ndışarı\n";
        append_text(&tab, "yerel\n");
        let local = "abc\nğ\nyerel\n";
        modes.poll_watchers(&shell);
        assert!(
            modes.has_prompt(tab.id()),
            "dirty external change must stay a conflict"
        );
        let conflict = shell
            .conflict_manager()
            .pending(tab.id())
            .cloned()
            .expect("pending conflict");
        assert_eq!(
            conflict.disk.as_ref().unwrap().text,
            expected_external,
            "external Windows-1254 text decoded with the tab encoding"
        );
        assert_eq!(tab.engine().text(), local);
        shell.save_current();
        let disk_after_external = TextEncoding::Windows1254
            .encode_checked(expected_external)
            .unwrap();
        assert_eq!(fs::read(&path).unwrap(), disk_after_external);
        assert!(
            shell.status_label().text().contains("changed on disk"),
            "status: {}",
            shell.status_label().text()
        );

        // Keep Local acknowledges the exact external bytes; the next save in
        // the same encoding succeeds instead of staying blocked forever.
        modes.resolve_conflict(tab.id(), ConflictChoice::KeepLocal);
        assert!(shell.save_tab(&tab, None));
        assert_eq!(
            fs::read(&path).unwrap(),
            TextEncoding::Windows1254.encode_checked(local).unwrap()
        );
        assert_eq!(
            tab.document_encoding().decoded_as(),
            TextEncoding::Windows1254
        );
        assert!(!tab.is_dirty());

        // Reload from Disk also preserves the explicit encoding.
        append_text(&tab, "ikinci\n");
        let reload_text = "dışarı\n";
        fs::write(
            &path,
            TextEncoding::Windows1254.encode_checked(reload_text).unwrap(),
        )
        .unwrap();
        modes.poll_watchers(&shell);
        assert!(modes.has_prompt(tab.id()));
        modes.resolve_conflict(tab.id(), ConflictChoice::ReloadDisk);
        assert_eq!(tab.engine().text(), reload_text);
        assert_eq!(
            tab.document_encoding().decoded_as(),
            TextEncoding::Windows1254
        );
        assert_eq!(
            tab.document_encoding().save_encoding(),
            TextEncoding::Windows1254
        );
        assert!(!tab.is_dirty());
        window.destroy();
        drop(shell);
    });
}

#[test]
fn t066_live_reopen_closed_recent_and_folder_keep_explicit_encoding() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("cp1254-recents");
        let profile = scratch.path("profile");
        let text = "Türkçe İstanbul\nğüşıöç\n";
        let path = scratch.write(
            "cerceve.txt",
            TextEncoding::Windows1254.encode_checked(text).unwrap(),
        );
        let (window, shell) = live_shell(&profile);
        let tab = shell
            .open_path_with_encoding(&path, Some(TextEncoding::Windows1254))
            .unwrap();
        assert_eq!(tab.engine().text(), text);

        // Reopen Closed File remembers the explicit encoding.
        shell.close_current();
        pump();
        assert!(tab_with_path(&shell, &path).is_none());
        assert!(press(&shell, "<Control><Shift>t"));
        pump();
        let reopened = tab_with_path(&shell, &path).expect("Reopen Closed succeeds");
        assert_eq!(reopened.engine().text(), text);
        assert_eq!(
            reopened.document_encoding().decoded_as(),
            TextEncoding::Windows1254
        );

        // Open Recent keeps the encoding too.
        shell.close_current();
        pump();
        window
            .activate_action("win.recent-file-0", None)
            .unwrap();
        pump();
        let recent = tab_with_path(&shell, &path).expect("Open Recent succeeds");
        assert_eq!(recent.engine().text(), text);
        assert_eq!(
            recent.document_encoding().decoded_as(),
            TextEncoding::Windows1254
        );

        // The folder panel reuses the remembered encoding for this path.
        shell.close_current();
        pump();
        let workspace = shell.workspace().expect("folder workspace");
        workspace.open_in_tab(&path).unwrap();
        pump();
        let folder_tab = tab_with_path(&shell, &path).expect("folder panel open succeeds");
        assert_eq!(folder_tab.engine().text(), text);
        assert_eq!(
            folder_tab.document_encoding().decoded_as(),
            TextEncoding::Windows1254
        );

        // A failed reopen leaves the closed entry on the stack so it can be
        // retried once the file is readable again.
        shell.close_current();
        pump();
        fs::write(&path, b"invalid \x81 byte\n").unwrap();
        assert!(press(&shell, "<Control><Shift>t"));
        pump();
        assert!(tab_with_path(&shell, &path).is_none());
        let recents = shell.recents().unwrap();
        assert_eq!(
            recents.recents().closed_entries().len(),
            1,
            "failed reopen keeps the closed entry"
        );
        fs::write(
            &path,
            TextEncoding::Windows1254.encode_checked(text).unwrap(),
        )
        .unwrap();
        assert!(press(&shell, "<Control><Shift>t"));
        pump();
        let retried = tab_with_path(&shell, &path).expect("retry after fixing the file");
        assert_eq!(retried.engine().text(), text);
        assert_eq!(
            retried.document_encoding().decoded_as(),
            TextEncoding::Windows1254
        );

        window.destroy();
        drop(shell);
    });
}

#[test]
fn t066_live_failed_save_as_does_not_arm_recreate_bypass() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("failed-save-as");
        let (window, shell) = live_shell(&scratch.path("profile"));
        let own = scratch.write("own.txt", b"base\n");
        let tab = shell.open_path(&own).unwrap();
        append_text(&tab, "dirty\n");

        // A Save As to a different target fails (missing parent directory).
        let bad_target = scratch.path("missing-dir/target.txt");
        assert!(!shell.save_tab(&tab, Some(&bad_target)));
        assert_eq!(tab.path().as_deref(), Some(own.as_path()));
        assert!(tab.is_dirty());

        // The failed Save As must not arm the current-file recreate bypass.
        // Deleting the tab's own file and saving must block the write instead
        // of silently recreating the file.
        fs::remove_file(&own).unwrap();
        assert!(!shell.save_tab(&tab, None));
        assert!(
            !own.exists(),
            "a failed Save As must not let an ordinary Save bypass the deleted-file check"
        );
        assert!(
            shell.status_label().text().contains("removed on disk"),
            "status: {}",
            shell.status_label().text()
        );
        assert_eq!(tab.engine().text(), "base\ndirty\n");
        window.destroy();
    });
}

#[test]
fn t066_live_conflict_prompt_refreshes_recreated_disk_and_compare_is_current() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("conflict-refresh");
        let (window, shell) = live_shell(&scratch.path("profile"));
        let path = scratch.write("recreated.txt", b"base\n");
        let tab = shell.open_path(&path).unwrap();
        append_text(&tab, "local\n");
        let modes = shell.file_modes().unwrap();

        // Delete the file while dirty: the prompt offers no disk version.
        fs::remove_file(&path).unwrap();
        modes.poll_watchers(&shell);
        assert!(modes.has_prompt(tab.id()));
        let dialog = modes.prompt_dialog(tab.id()).expect("conflict dialog");
        assert!(!dialog.reload_button().is_sensitive());

        // The buffer changes while the non-modal prompt stays open, and the
        // file is recreated externally with new content.
        append_text(&tab, "later local edit\n");
        let local = tab.engine().text();
        fs::write(&path, b"recreated external\n").unwrap();
        modes.poll_watchers(&shell);
        assert!(
            dialog.reload_button().is_sensitive(),
            "the existing prompt must pick up the readable recreated file"
        );
        assert!(
            !dialog.detail_text().contains("deleted"),
            "prompt still describes the old deletion: {}",
            dialog.detail_text()
        );

        // Compare must show the current buffer and latest external version.
        dialog.compare_button().emit_clicked();
        pump();
        assert!(dialog.comparison_visible());
        assert_eq!(dialog.local_text(), local);
        assert_eq!(dialog.external_text(), "recreated external\n");
        assert_eq!(
            shell
                .conflict_manager()
                .pending(tab.id())
                .and_then(|conflict| conflict.disk.as_ref())
                .map(|disk| disk.text.as_str()),
            Some("recreated external\n")
        );

        // Reload through the refreshed prompt loads the recreated version.
        dialog.reload_button().emit_clicked();
        pump();
        assert_eq!(tab.engine().text(), "recreated external\n");
        assert!(!tab.is_dirty());
        assert!(!modes.has_prompt(tab.id()));
        window.destroy();
    });
}

#[test]
fn t066_live_restore_clamps_changed_file_view_and_keeps_selection_direction() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("restore-clamp");
        let profile = scratch.path("profile");
        let path = scratch.write("clamp.txt", "ab\ncd\n".as_bytes());

        {
            let (window, shell) = live_shell(&profile);
            let tab = shell.open_path(&path).unwrap();
            tab.set_cursor_byte(2);
            let runtime = shell.session().unwrap();
            runtime.flush(shell.tabs()).unwrap();
            drop(runtime);
            window.destroy();
            drop(shell);
            drop(window);
        }

        // Byte 2 is now inside the two-byte 'é' scalar.
        fs::write(&path, "aé\ncd\n".as_bytes()).unwrap();
        let (window, shell) = live_shell(&profile);
        let restored = tab_with_path(&shell, &path).expect("changed file restored");
        assert_eq!(restored.engine().text(), "aé\ncd\n");
        assert_eq!(
            restored.cursor_byte(),
            1,
            "saved cursor inside a multibyte scalar clamps to its start"
        );

        let invalid_selection = rustpad_session::state::ViewState {
            cursor: 2,
            anchor: Some(5),
            ..rustpad_session::state::ViewState::default()
        };
        restored.apply_view_state(&invalid_selection, false);
        let state = restored.view_state(false);
        assert_eq!(state.cursor, 1);
        assert_eq!(state.anchor, Some(5));

        // A reversed selection keeps the caret at its saved (cursor) end.
        let reversed = rustpad_session::state::ViewState {
            cursor: 5,
            anchor: Some(1),
            ..rustpad_session::state::ViewState::default()
        };
        restored.apply_view_state(&reversed, false);
        let state = restored.view_state(false);
        assert_eq!(state.cursor, 5);
        assert_eq!(state.anchor, Some(1));

        // Split restoration clamps the invalid offset instead of resetting
        // the secondary pane to the start of the document.
        restored
            .split(rustpad_editor::split::SplitOrientation::Horizontal)
            .unwrap();
        restored.apply_view_state(&invalid_selection, true);
        let secondary = restored.secondary_pane().unwrap();
        assert_eq!(secondary.caret(), Some(1));
        assert_eq!(secondary.selection(), Some(1..5));

        window.destroy();
        drop(shell);
    });
}

#[test]
fn t066_live_reopen_with_encoding_updates_recent_entry() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("reopen-recent-encoding");
        let profile = scratch.path("profile");
        let (window, shell) = live_shell(&profile);
        let text = "İstanbul ışık\n";
        let path = scratch.write("turkce.txt", text.as_bytes());
        let tab = shell.open_path(&path).unwrap();
        assert_eq!(tab.document_encoding().decoded_as(), TextEncoding::Utf8);
        assert_eq!(
            shell
                .recents()
                .unwrap()
                .recents()
                .encoding_for(&path),
            None,
            "auto-detected UTF-8 is re-detected on reopen, not remembered as an explicit codec"
        );

        // Another program replaces the bytes with Windows-1254; the user
        // reopens the already-open tab with the correct explicit codec.
        let cp1254 = TextEncoding::Windows1254.encode_checked(text).unwrap();
        fs::write(&path, &cp1254).unwrap();
        window
            .activate_action(
                "win.reopen-with-encoding",
                Some(&"windows-1254".to_variant()),
            )
            .unwrap();
        pump();
        assert_eq!(tab.engine().text(), text);
        assert_eq!(
            tab.document_encoding().decoded_as(),
            TextEncoding::Windows1254
        );
        assert_eq!(
            shell
                .recents()
                .unwrap()
                .recents()
                .encoding_for(&path),
            Some(TextEncoding::Windows1254),
            "Reopen with Encoding refreshes the remembered recent encoding"
        );

        // Closing and opening the recent entry reuses the new codec.
        shell.close_current();
        pump();
        assert!(tab_with_path(&shell, &path).is_none());
        window
            .activate_action("win.recent-file-0", None)
            .unwrap();
        pump();
        let reopened = tab_with_path(&shell, &path).expect("Open Recent decodes with the new codec");
        assert_eq!(reopened.engine().text(), text);
        assert_eq!(
            reopened.document_encoding().decoded_as(),
            TextEncoding::Windows1254
        );
        assert_eq!(fs::read(&path).unwrap(), cp1254);

        window.destroy();
        drop(shell);
    });
}

#[test]
fn t066_live_folder_workspace_root_persists_and_has_menu() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("workspace-root");
        let profile = scratch.path("profile");
        let project = scratch.path("project");
        fs::create_dir_all(&project).unwrap();
        let file = project.join("inside.txt");
        fs::write(&file, b"inside\n").unwrap();

        let (window, shell) = live_shell(&profile);
        let wiring = shell.workspace().expect("workspace wiring");
        assert!(shell.actions().lookup_action("workspace-open-folder").is_some());
        let mut entries = Vec::new();
        collect_menu_entries(shell.menu_model().upcast_ref(), &mut entries);
        for action in ["win.workspace-toggle", "win.workspace-open-folder"] {
            assert!(
                entries.iter().any(|(item, _, _)| item == action),
                "missing workspace menu entry {action}"
            );
        }

        wiring.set_root(&project).unwrap();
        assert_eq!(wiring.panel().root(), project);
        wait_until("folder panel loads chosen root", || {
            wiring.panel().visible_paths().contains(&file)
        });
        wiring.panel().collapse_button().emit_clicked();
        assert!(!wiring.panel().widget().is_visible());
        let runtime = shell.session().expect("session runtime");
        runtime.flush(shell.tabs()).unwrap();
        drop(runtime);
        window.destroy();
        drop(shell);
        drop(window);

        let (window2, shell2) = live_shell(&profile);
        let wiring2 = shell2.workspace().expect("workspace wiring restored");
        assert_eq!(
            wiring2.panel().root(),
            project,
            "saved folder workspace root is restored"
        );
        assert!(!wiring2.panel().widget().is_visible(), "the entire panel stays hidden on restart");
        window2.activate_action("win.workspace-toggle", None).unwrap();
        assert!(wiring2.panel().widget().is_visible());
        wait_until("restored folder panel loads files", || {
            wiring2.panel().visible_paths().contains(&file)
        });
        let missing = scratch.path("does-not-exist");
        assert!(wiring2.set_root(&missing).is_err());
        assert_eq!(
            wiring2.panel().root(),
            project,
            "invalid root leaves the panel unchanged"
        );
        window2.destroy();
        drop(shell2);
        drop(window2);
    });
}

#[test]
fn t066_live_folder_replace_preserves_explicit_windows1254_encoding() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("folder-replace-1254");
        let (window, shell) = live_shell(&scratch.path("profile"));
        let search = shell.search().expect("search wiring installed");
        search.set_backup_root(scratch.path("backups"));
        let root = scratch.path("project");
        fs::create_dir_all(&root).unwrap();
        let path = scratch.write("project/ascii.txt", b"old text\n");

        let tab = shell
            .open_path_with_encoding(&path, Some(TextEncoding::Windows1254))
            .unwrap();
        assert_eq!(
            tab.document_encoding().decoded_as(),
            TextEncoding::Windows1254
        );

        assert!(press(&shell, "<Control><Shift>f"));
        pump();
        let dialog = search.dialog().clone();
        dialog
            .folder_entry()
            .set_text(&root.display().to_string());
        dialog.query_entry().set_text("old");
        dialog.replace_entry().set_text("ğ");
        dialog.action_button(FindAction::ReplaceAll).emit_clicked();
        wait_until("folder replacement preview", || {
            search.confirmation().is_some()
        });
        let confirmation = search.confirmation().unwrap();
        assert_eq!(
            confirmation.preview().file(&path).unwrap().encoding(),
            TextEncoding::Windows1254
        );
        confirmation.confirm_button().emit_clicked();
        pump();

        let expected = TextEncoding::Windows1254.encode_checked("ğ text\n").unwrap();
        assert_eq!(expected, [0xF0, b' ', b't', b'e', b'x', b't', b'\n']);
        assert_eq!(fs::read(&path).unwrap(), expected);
        assert_eq!(tab.engine().text(), "ğ text\n");
        assert_eq!(
            tab.document_encoding().decoded_as(),
            TextEncoding::Windows1254
        );
        assert_eq!(
            tab.document_encoding().save_encoding(),
            TextEncoding::Windows1254
        );
        assert!(!tab.is_dirty());
        window.destroy();
        drop(shell);
    });
}

#[test]
fn t066_live_reopen_paths_redetect_bom_changes() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("bom-reopen-paths");
        let (window, shell) = live_shell(&scratch.path("profile"));
        let modes = shell.file_modes().unwrap();
        let recents = shell.recents().unwrap();

        // A BOM file opened normally does not remember its auto-detected codec
        // as an explicit one, and Reopen Closed re-detects after the BOM was
        // removed while the file was closed.
        let bom_path = scratch.write("bom.txt", b"\xEF\xBB\xBFabc\n");
        let tab = shell.open_path(&bom_path).unwrap();
        assert_eq!(tab.document_encoding().decoded_as(), TextEncoding::Utf8Bom);
        assert!(!tab.encoding_explicit());
        assert_eq!(recents.encoding_for(&bom_path), None);
        shell.close_current();
        pump();
        assert_eq!(
            recents
                .recents()
                .closed_entries()
                .first()
                .and_then(|closed| closed.encoding),
            None,
            "the closed entry must not store an auto-detected BOM codec"
        );
        fs::write(&bom_path, b"abc\n").unwrap();
        assert!(press(&shell, "<Control><Shift>t"));
        pump();
        let reopened =
            tab_with_path(&shell, &bom_path).expect("Reopen Closed reopens plain UTF-8");
        assert_eq!(reopened.engine().text(), "abc\n");
        assert_eq!(
            reopened.document_encoding().decoded_as(),
            TextEncoding::Utf8
        );
        assert!(!reopened.encoding_explicit());

        // Open Recent re-detects a BOM added while closed, and the watcher
        // keeps re-detecting BOM changes on the reopened tab.
        shell.close_current();
        pump();
        fs::write(&bom_path, b"\xEF\xBB\xBFabc\n").unwrap();
        window
            .activate_action("win.recent-file-0", None)
            .unwrap();
        pump();
        let recent_tab =
            tab_with_path(&shell, &bom_path).expect("Open Recent reopens the BOM file");
        assert_eq!(recent_tab.engine().text(), "abc\n");
        assert!(!recent_tab.engine().text().starts_with('\u{FEFF}'));
        assert_eq!(
            recent_tab.document_encoding().decoded_as(),
            TextEncoding::Utf8Bom
        );
        assert!(!recent_tab.encoding_explicit());
        fs::write(&bom_path, b"abc\n").unwrap();
        modes.poll_watchers(&shell);
        assert_eq!(recent_tab.engine().text(), "abc\n");
        assert!(!recent_tab.engine().text().starts_with('\u{FEFF}'));
        assert_eq!(
            recent_tab.document_encoding().decoded_as(),
            TextEncoding::Utf8
        );

        // The folder panel also re-detects instead of forcing a remembered
        // auto-detected codec.
        shell.close_current();
        pump();
        fs::write(&bom_path, b"\xEF\xBB\xBFabc\n").unwrap();
        let workspace = shell.workspace().expect("folder workspace");
        workspace.open_in_tab(&bom_path).unwrap();
        pump();
        let folder_tab =
            tab_with_path(&shell, &bom_path).expect("folder panel opens the file");
        assert_eq!(folder_tab.engine().text(), "abc\n");
        assert_eq!(
            folder_tab.document_encoding().decoded_as(),
            TextEncoding::Utf8Bom
        );
        assert!(!folder_tab.encoding_explicit());
        assert_eq!(recents.encoding_for(&bom_path), None);

        // Reopen Closed on a plain UTF-8 tab followed by an external BOM
        // addition reloads without a literal U+FEFF and saves cleanly.
        let plain_path = scratch.write("plain.txt", b"abc\n");
        let plain = shell.open_path(&plain_path).unwrap();
        assert_eq!(plain.document_encoding().decoded_as(), TextEncoding::Utf8);
        shell.close_current();
        pump();
        assert!(press(&shell, "<Control><Shift>t"));
        pump();
        let reopened_plain =
            tab_with_path(&shell, &plain_path).expect("Reopen Closed reopens plain.txt");
        assert!(!reopened_plain.encoding_explicit());
        assert_eq!(recents.encoding_for(&plain_path), None);
        fs::write(&plain_path, b"\xEF\xBB\xBFabc\n").unwrap();
        modes.poll_watchers(&shell);
        assert_eq!(reopened_plain.engine().text(), "abc\n");
        assert!(!reopened_plain.engine().text().starts_with('\u{FEFF}'));
        assert_eq!(
            reopened_plain.document_encoding().decoded_as(),
            TextEncoding::Utf8Bom
        );
        assert!(!reopened_plain.is_dirty());
        append_text(&reopened_plain, "edited\n");
        assert!(
            shell.save_tab(&reopened_plain, None),
            "status: {}",
            shell.status_label().text()
        );
        assert_eq!(
            fs::read(&plain_path).unwrap(),
            b"\xEF\xBB\xBFabc\nedited\n"
        );
        window.destroy();
        drop(shell);
    });
}

#[test]
fn t066_live_save_as_custom_encoding_reports_conflict_prompt() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("save-as-custom-conflict");
        let (window, shell) = live_shell(&scratch.path("profile"));
        let old_bytes: &[u8] = b"eski \xFE\n"; // Windows-1254, not UTF-8.

        let source_text = "İzmir ışık\n";
        let source = scratch.write(
            "source1254.txt",
            TextEncoding::Windows1254.encode_checked(source_text).unwrap(),
        );
        let tab = shell
            .open_path_with_encoding(&source, Some(TextEncoding::Windows1254))
            .unwrap();
        append_text(&tab, "ğ\n");
        let local_text = format!("{source_text}ğ\n");

        // Existing undecodable target changed after the chooser captured it.
        let target = scratch.write("target1254.txt", old_bytes);
        let observed = WriteExpectation::capture(shell.store().as_ref(), &target).unwrap();
        assert_eq!(observed, WriteExpectation::ExactBytes(old_bytes.to_vec()));
        fs::write(&target, b"degisti \xFD\n").unwrap();
        assert!(!shell.save_tab_with_expectation(&tab, Some(&target), Some(observed)));
        assert_eq!(fs::read(&target).unwrap(), b"degisti \xFD\n");
        assert!(
            shell.status_label().text().contains("changed on disk"),
            "status: {}",
            shell.status_label().text()
        );
        let pending = shell
            .conflict_manager()
            .pending(tab.id())
            .cloned()
            .expect("blocked custom-encoding Save As retains a conflict");
        assert_eq!(pending.path, target);
        assert_eq!(pending.local, local_text);
        assert!(
            shell.conflict_manager().is_save_as_conflict(tab.id()),
            "the blocked target is marked as a Save As target conflict"
        );
        assert_eq!(
            shell
                .conflict_manager()
                .baseline(tab.id())
                .map(|baseline| baseline.path.clone()),
            Some(source.clone()),
            "the document's own baseline is preserved"
        );
        let modes = shell.file_modes().unwrap();
        assert!(modes.has_prompt(tab.id()), "conflict dialog is shown");
        let dialog = modes.prompt_dialog(tab.id()).expect("conflict prompt");
        assert!(
            !dialog.reload_button().is_sensitive(),
            "a Save As target conflict cannot reload into the buffer"
        );

        // Keep Local dismisses the target conflict without rebinding the tab.
        modes.resolve_conflict(tab.id(), ConflictChoice::KeepLocal);
        assert!(!modes.has_prompt(tab.id()));
        assert!(shell.conflict_manager().pending(tab.id()).is_none());
        assert_eq!(tab.path().as_deref(), Some(source.as_path()));
        assert_eq!(tab.engine().text(), local_text);
        assert!(tab.is_dirty());
        assert!(
            shell.save_tab(&tab, Some(&source)),
            "the source file still saves after the blocked Save As: {}",
            shell.status_label().text()
        );
        assert_eq!(
            fs::read(&source).unwrap(),
            TextEncoding::Windows1254.encode_checked(&local_text).unwrap()
        );

        // A new target that appears while choosing is also reported as a Save
        // As target conflict with a prompt, and Cancel keeps it pending.
        let appeared = scratch.path("appeared1254.txt");
        let observed = WriteExpectation::capture(shell.store().as_ref(), &appeared).unwrap();
        assert_eq!(observed, WriteExpectation::Absent);
        fs::write(&appeared, b"external\n").unwrap();
        append_text(&tab, "ikinci\n");
        assert!(!shell.save_tab_with_expectation(&tab, Some(&appeared), Some(observed)));
        assert_eq!(fs::read(&appeared).unwrap(), b"external\n");
        assert!(shell.conflict_manager().is_save_as_conflict(tab.id()));
        assert!(modes.has_prompt(tab.id()));
        modes.resolve_conflict(tab.id(), ConflictChoice::Cancel);
        assert!(!modes.has_prompt(tab.id()));
        assert!(
            shell.conflict_manager().pending(tab.id()).is_some(),
            "Cancel leaves the target conflict pending"
        );
        modes.resolve_conflict(tab.id(), ConflictChoice::KeepLocal);
        assert!(shell.conflict_manager().pending(tab.id()).is_none());
        assert_eq!(tab.path().as_deref(), Some(source.as_path()));
        window.destroy();
        drop(shell);
    });
}

#[test]
fn t066_live_custom_save_as_conflict_preserves_own_file_priority() {
    gtk_thread::run(|| {
        let scratch = Scratch::new("save-as-custom-own-priority");
        let (window, shell) = live_shell(&scratch.path("profile"));
        let source_text = "İzmir ışık\n";
        let source = scratch.write(
            "own1254.txt",
            TextEncoding::Windows1254.encode_checked(source_text).unwrap(),
        );
        let tab = shell
            .open_path_with_encoding(&source, Some(TextEncoding::Windows1254))
            .unwrap();
        append_text(&tab, "ğ\n");
        let local_text = format!("{source_text}ğ\n");
        let modes = shell.file_modes().unwrap();

        // The document's own file has a pending conflict while the buffer is
        // dirty.
        let external_text = "dışarı\n";
        let external_bytes = TextEncoding::Windows1254
            .encode_checked(external_text)
            .unwrap();
        fs::write(&source, &external_bytes).unwrap();
        modes.poll_watchers(&shell);
        assert!(modes.has_prompt(tab.id()));
        let own = shell
            .conflict_manager()
            .pending(tab.id())
            .cloned()
            .expect("own-file conflict");
        assert_eq!(own.path, source);
        assert!(!shell.conflict_manager().is_save_as_conflict(tab.id()));

        // A blocked custom-encoding Save As target must not replace the own
        // conflict, its prompt or the document's baseline.
        let old_bytes: &[u8] = b"eski \xFE\n";
        let target = scratch.write("target-own-priority.txt", old_bytes);
        let observed = WriteExpectation::capture(shell.store().as_ref(), &target).unwrap();
        assert_eq!(observed, WriteExpectation::ExactBytes(old_bytes.to_vec()));
        fs::write(&target, b"degisti \xFD\n").unwrap();
        assert!(!shell.save_tab_with_expectation(&tab, Some(&target), Some(observed)));
        assert_eq!(fs::read(&target).unwrap(), b"degisti \xFD\n");
        assert_eq!(fs::read(&source).unwrap(), external_bytes);
        assert!(
            shell.status_label().text().contains("changed on disk"),
            "status: {}",
            shell.status_label().text()
        );
        let after = shell
            .conflict_manager()
            .pending(tab.id())
            .cloned()
            .expect("own conflict remains pending");
        assert_eq!(
            after.path, source,
            "own-file conflict keeps priority over the Save As target"
        );
        assert!(!shell.conflict_manager().is_save_as_conflict(tab.id()));
        assert!(modes.has_prompt(tab.id()), "own-file prompt stays open");
        assert_eq!(tab.path().as_deref(), Some(source.as_path()));
        assert_eq!(tab.engine().text(), local_text);
        assert_eq!(
            shell
                .conflict_manager()
                .baseline(tab.id())
                .map(|baseline| baseline.path.clone()),
            Some(source.clone()),
            "the document baseline is not moved to the Save As target"
        );
        wait_until("focus returns to the editor after the conflict", || {
            tab.has_editor_focus()
        });

        // Resolve the own file, then a deliberate retry of Save As succeeds.
        modes.resolve_conflict(tab.id(), ConflictChoice::KeepLocal);
        assert!(shell.conflict_manager().pending(tab.id()).is_none());
        assert_eq!(tab.path().as_deref(), Some(source.as_path()));
        assert!(
            shell.save_tab_with_expectation(&tab, Some(&target), None),
            "status: {}",
            shell.status_label().text()
        );
        assert_eq!(
            fs::read(&target).unwrap(),
            TextEncoding::Windows1254
                .encode_checked(&local_text)
                .unwrap()
        );
        assert_eq!(
            fs::read(&source).unwrap(),
            external_bytes,
            "the original file stays untouched by Save As"
        );
        assert_eq!(tab.path().as_deref(), Some(target.as_path()));
        assert!(!tab.is_dirty());
        window.destroy();
        drop(shell);
    });
}
