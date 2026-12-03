use std::{
    collections::BTreeMap,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};

use ::typst::foundations::Bytes;
use reflexo_typst::{
    path::{unix_slash, PathClean},
    vfs::{notify::NotifyMessage, FileSnapshot, FilesystemEvent, FsProvider},
    watch_deps, EntryReader, ImmutStr, TypstSystemWorld, WorldDeps,
};
use serde::Serialize;
use tokio::sync::{broadcast, mpsc};

use crate::{
    args::MetaSource,
    book::ChapterItem,
    project::Project,
    render::{snap_layout_width, SearchRenderer, THEME_LIST},
    tui, tui_hint, tui_info,
    utils::make_absolute,
};

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(hi), Some(lo)) = (hi, lo) {
                out.push(((hi << 4) | lo) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn resolve_chapter_from_location(
    chapters: &[ChapterItem],
    path_to_root: &str,
    raw_location: &str,
) -> Option<ImmutStr> {
    let without_query = raw_location.split(['?', '#']).next().unwrap_or("");
    let decoded = percent_decode(without_query);

    let stripped = if !path_to_root.is_empty() && path_to_root != "/" {
        decoded
            .strip_prefix(path_to_root)
            .or_else(|| decoded.strip_prefix(path_to_root.trim_end_matches('/')))
            .unwrap_or(&decoded)
    } else {
        &decoded
    };
    let rel = stripped.trim_start_matches('/');

    let has_chapter = |candidate: &str| {
        chapters
            .iter()
            .any(|c| c.path.as_deref() == Some(candidate))
    };

    if rel.is_empty() || rel == "index.html" {
        if rel == "index.html" && has_chapter("index.typ") {
            return Some(ImmutStr::from("index.typ"));
        }
        return chapters.iter().find_map(|c| c.path.clone());
    }

    if rel.ends_with(".html") {
        let typ_path = unix_slash(&PathBuf::from(rel).with_extension("typ"));
        if has_chapter(&typ_path) {
            return Some(typ_path.into());
        }
        return None;
    }

    if has_chapter(rel) {
        return Some(ImmutStr::from(rel));
    }

    None
}

fn variant_is_fresh(
    compiled_variants: &BTreeMap<(ImmutStr, ImmutStr), (u64, Option<f64>)>,
    full_build_gen: u64,
    vfs_gen: u64,
    chapter: &ImmutStr,
    theme_key: &ImmutStr,
    req_width: Option<f64>,
) -> bool {
    let (compiled_gen, compiled_width) = compiled_variants
        .get(&(chapter.clone(), theme_key.clone()))
        .copied()
        .unwrap_or((full_build_gen, None));
    if compiled_gen != vfs_gen {
        return false;
    }
    match (compiled_width, req_width) {
        (None, _) => true,
        (Some(_), None) => false,
        (Some(cw), Some(rw)) => (cw - rw).abs() < 1e-2,
    }
}

fn collect_candidate_paths(path: &Path) -> Vec<PathBuf> {
    let clean = make_absolute(path).clean();
    let mut paths = vec![clean.clone()];
    if let Ok(canon) = std::fs::canonicalize(&clean) {
        let canon_clean = canon.clean();
        if canon_clean != clean {
            paths.push(canon_clean);
        }
    }
    paths
}

impl Project {
    fn resolve_chapter_path(&self, raw_location: &str) -> Option<ImmutStr> {
        resolve_chapter_from_location(&self.chapters, &self.args.path_to_root, raw_location)
    }

    fn apply_hold_path(
        &self,
        active_files: &mut BTreeMap<ImmutStr, usize>,
        raw_path: &str,
        inc: bool,
    ) -> Option<(ImmutStr, bool)> {
        let path = self.resolve_chapter_path(raw_path)?;

        let mut changed = false;
        if inc {
            *active_files.entry(path.clone()).or_insert_with(|| {
                changed = true;
                0
            }) += 1;
        } else {
            match active_files.entry(path.clone()) {
                std::collections::btree_map::Entry::Occupied(mut e) => {
                    if *e.get() > 1 {
                        *e.get_mut() -= 1;
                    } else {
                        changed = true;
                        e.remove();
                    }
                }
                std::collections::btree_map::Entry::Vacant(_) => {}
            }
        }
        Some((path, changed))
    }

    fn chapter_for_abs_path(&self, abs_path: &Path) -> Option<ImmutStr> {
        let root_clean = self.tr.ctx.root_dir.clean();
        let root_canon = std::fs::canonicalize(&root_clean)
            .map(|p| p.clean())
            .unwrap_or_else(|_| root_clean.clone());

        for candidate in collect_candidate_paths(abs_path) {
            let rel = candidate
                .strip_prefix(&root_clean)
                .or_else(|_| candidate.strip_prefix(&root_canon))
                .ok();
            if let Some(rel) = rel {
                let rel_str = unix_slash(rel);
                if self
                    .chapters
                    .iter()
                    .any(|c| c.path.as_deref() == Some(rel_str.as_str()))
                {
                    return Some(rel_str.into());
                }
            }
        }
        None
    }

    pub(crate) async fn watch(
        &mut self,
        mut hb_rx: mpsc::UnboundedReceiver<ServeEvent>,
        tx: broadcast::Sender<WatchSignal>,
        latest_revision: Arc<AtomicU64>,
        addr: Option<SocketAddr>,
    ) {
        if self.build().is_ok() {
            latest_revision.fetch_add(1, Ordering::AcqRel);
        }
        let (dep_tx, dep_rx) = mpsc::unbounded_channel();
        let (fs_tx, mut fs_rx) = mpsc::unbounded_channel();
        tokio::spawn(watch_deps(dep_rx, move |event| {
            let _ = fs_tx.send(event);
        }));

        let need_compile = self.need_compile();
        let finish = |world: &mut TypstSystemWorld| {
            // Notify the new file dependencies.
            let mut deps = vec![];
            world.iter_dependencies(&mut |dep| {
                if let Ok(x) = world.file_path(dep).and_then(|e| e.to_err()) {
                    deps.push(x.into())
                }
            });

            tui_info!("Watching {} files for changes...", deps.len());
            let _ = dep_tx.send(NotifyMessage::SyncDependency(Box::new(deps)));

            if need_compile {
                comemo::evict(10);
                world.evict_source_cache(30);
                world.evict_vfs(60);
            }

            if let Some(addr) = &addr {
                tui_hint!("Server started at http://{addr}");
            }
        };

        let mut snap = self.tr.snapshot();
        let mut world = snap.world.clone();
        // first report.
        finish(&mut world);

        let mut active_files: BTreeMap<ImmutStr, usize> = BTreeMap::new();
        let mut active_theme: Option<ImmutStr> = None;
        let mut active_width: Option<f64> = None;
        let mut vfs_generation: u64 = 1;
        let mut full_build_gen: u64 = 1;
        let mut compiled_variants: BTreeMap<(ImmutStr, ImmutStr), (u64, Option<f64>)> =
            BTreeMap::new();
        let mut last_shadow_seq: BTreeMap<PathBuf, u64> = BTreeMap::new();

        let is_static_html = self.tr.is_static_html();

        loop {
            enum WatchEvent {
                Fs(FilesystemEvent),
                Serve(ServeEvent),
            }

            let event = tokio::select! {
                event = fs_rx.recv() => {
                    match event {
                        Some(e) => WatchEvent::Fs(e),
                        None => break,
                    }
                }
                Some(c) = hb_rx.recv() => WatchEvent::Serve(c),
            };

            let mut fs_events: Vec<FilesystemEvent> = Vec::new();
            let mut pending_shadows: BTreeMap<PathBuf, Option<String>> = BTreeMap::new();
            let mut touched_client_chapters: Vec<ImmutStr> = Vec::new();

            let update_client_prefs =
                |theme: Option<ImmutStr>,
                 width: Option<f64>,
                 active_theme: &mut Option<ImmutStr>,
                 active_width: &mut Option<f64>| {
                    if let Some(t) = theme {
                        if THEME_LIST.contains(&t.as_ref()) {
                            *active_theme = Some(t);
                        }
                    }
                    if let Some(w) = width {
                        if w.is_finite() && w > 0.0 {
                            *active_width = Some(snap_layout_width(w));
                        }
                    }
                };

            let mut apply_serve_event =
                |ev: ServeEvent,
                 active_files: &mut BTreeMap<ImmutStr, usize>,
                 active_theme: &mut Option<ImmutStr>,
                 active_width: &mut Option<f64>| {
                    match ev {
                        ServeEvent::HoldPath {
                            path,
                            inc,
                            theme,
                            width,
                        } => {
                            if inc {
                                update_client_prefs(theme, width, active_theme, active_width);
                            }
                            if let Some((resolved, _)) =
                                self.apply_hold_path(active_files, &path, inc)
                            {
                                if inc {
                                    touched_client_chapters.push(resolved);
                                }
                            }
                        }
                        ServeEvent::ClientState { path, theme, width } => {
                            update_client_prefs(theme, width, active_theme, active_width);
                            if let Some(resolved) = self.resolve_chapter_path(&path) {
                                touched_client_chapters.push(resolved);
                            }
                        }
                        ServeEvent::ShadowFile { path, content, seq } => {
                            let abs = make_absolute(&path).clean();
                            if let Some(seq_num) = seq {
                                if let Some(&prev) = last_shadow_seq.get(&abs) {
                                    if seq_num < prev {
                                        return;
                                    }
                                }
                                last_shadow_seq.insert(abs.clone(), seq_num);
                            }
                            pending_shadows.insert(abs, content);
                        }
                    }
                };

            match event {
                WatchEvent::Fs(ev) => fs_events.push(ev),
                WatchEvent::Serve(ev) => {
                    apply_serve_event(ev, &mut active_files, &mut active_theme, &mut active_width);
                }
            }

            // Coalesce any queued events so rapid typing or bursts compile only the latest state.
            while let Ok(ev) = hb_rx.try_recv() {
                apply_serve_event(ev, &mut active_files, &mut active_theme, &mut active_width);
            }
            while let Ok(ev) = fs_rx.try_recv() {
                fs_events.push(ev);
            }

            let has_fs = !fs_events.is_empty();
            let has_shadows = !pending_shadows.is_empty();
            let mut meta_dirty = has_fs;

            if has_fs || has_shadows {
                vfs_generation += 1;

                let mut matching_fids = Vec::new();
                if has_shadows {
                    let shadow_candidates: BTreeMap<PathBuf, PathBuf> = pending_shadows
                        .keys()
                        .flat_map(|p| {
                            collect_candidate_paths(p)
                                .into_iter()
                                .map(move |cand| (cand, p.clone()))
                        })
                        .collect();

                    world.iter_dependencies(&mut |dep| {
                        if let Ok(x) = world.file_path(dep).and_then(|e| e.to_err()) {
                            let dep_path = make_absolute(&x).clean();
                            if let Some(orig) = shadow_candidates.get(&dep_path) {
                                matching_fids.push((orig.clone(), dep));
                            }
                        }
                    });

                    let entry_state = self.tr.universe().entry_state();
                    for orig in pending_shadows.keys() {
                        for cand in collect_candidate_paths(orig) {
                            if let Ok(Some(selected)) =
                                entry_state.try_select_path_in_workspace(&cand)
                            {
                                if let Some(fid) = selected.main() {
                                    matching_fids.push((orig.clone(), fid));
                                }
                            }
                        }
                    }

                    if matches!(self.meta_source, MetaSource::Outline) {
                        meta_dirty = true;
                    }
                }

                self.tr.reset_snapshot();
                self.tr.universe_mut().increment_revision(|verse| {
                    let mut vfs = verse.vfs();
                    for ev in fs_events {
                        vfs.notify_fs_event(ev);
                    }
                    for (abs_path, maybe_text) in &pending_shadows {
                        if abs_path.file_name().is_some_and(|n| n == "book.typ") {
                            meta_dirty = true;
                        }
                        let candidates = collect_candidate_paths(abs_path);
                        match maybe_text {
                            Some(text) => {
                                let snap = FileSnapshot::from(Ok(Bytes::from_string(text.clone())));
                                for cand in &candidates {
                                    let _ = vfs.map_shadow(cand, snap.clone());
                                }
                                for (dep_path, fid) in &matching_fids {
                                    if dep_path == abs_path {
                                        let _ = vfs.map_shadow_by_id(*fid, snap.clone());
                                    }
                                }
                            }
                            None => {
                                for cand in &candidates {
                                    let _ = vfs.unmap_shadow(cand);
                                }
                                for (dep_path, fid) in &matching_fids {
                                    if dep_path == abs_path {
                                        vfs.remove_shadow_by_id(*fid);
                                    }
                                }
                            }
                        }
                    }
                    // Always mark view changed AFTER mapping/unmapping shadows so
                    // tinymist-vfs does not reset view_changed on unchanged slots.
                    let _ = vfs.change_view();
                });

                let _ = tui::clear();
                if meta_dirty {
                    let _ = tokio::task::block_in_place(|| self.build_meta());
                }

                snap = self.tr.snapshot();
                world = snap.world.clone();
            } else {
                // Only client HoldPath/ClientState updates arrived.
                // Recompile only if any touched chapter is stale for the current theme/width.
                let mut stale_filter: BTreeMap<ImmutStr, usize> = BTreeMap::new();
                let theme_key = if is_static_html {
                    ImmutStr::from("")
                } else {
                    active_theme
                        .clone()
                        .unwrap_or_else(|| ImmutStr::from(THEME_LIST[0]))
                };
                let req_width = if is_static_html { None } else { active_width };

                for ch in &touched_client_chapters {
                    if !variant_is_fresh(
                        &compiled_variants,
                        full_build_gen,
                        vfs_generation,
                        ch,
                        &theme_key,
                        req_width,
                    ) {
                        stale_filter.insert(ch.clone(), 1);
                    }
                }

                if stale_filter.is_empty() {
                    continue;
                }

                let _ = tui::clear();
                tui_info!("Recompiling active chapter variant: {stale_filter:?}");

                let only_theme = if is_static_html {
                    None
                } else {
                    Some(theme_key.clone())
                };
                let compile_res = tokio::task::block_in_place(|| {
                    self.compile_once_with(
                        &stale_filter,
                        SearchRenderer::new(),
                        false,
                        only_theme.as_ref(),
                        req_width,
                    )
                });

                if let Ok(changed_paths) = compile_res {
                    for ch in stale_filter.keys() {
                        compiled_variants
                            .insert((ch.clone(), theme_key.clone()), (vfs_generation, req_width));
                    }
                    if !changed_paths.is_empty() {
                        let rev = latest_revision.fetch_add(1, Ordering::AcqRel) + 1;
                        let _ = tx.send(WatchSignal::Reload(ReloadPayload {
                            rev,
                            meta_changed: false,
                            paths: changed_paths.into_iter().map(|p| p.to_string()).collect(),
                        }));
                    }
                }
                finish(&mut world);
                continue;
            }

            let is_live_only = has_shadows && !has_fs;
            let only_theme = if is_live_only && !is_static_html {
                active_theme.clone()
            } else {
                None
            };
            let only_width = if is_live_only && !is_static_html {
                active_width
            } else {
                None
            };

            let mut shadow_chapter_filter: BTreeMap<ImmutStr, usize> = BTreeMap::new();
            let compile_filter = if !active_files.is_empty() {
                &active_files
            } else if is_live_only && !meta_dirty {
                let mut all_known_chapters = true;
                for abs_path in pending_shadows.keys() {
                    if let Some(ch) = self.chapter_for_abs_path(abs_path) {
                        shadow_chapter_filter.insert(ch, 1);
                    } else {
                        all_known_chapters = false;
                        break;
                    }
                }
                if all_known_chapters && !shadow_chapter_filter.is_empty() {
                    &shadow_chapter_filter
                } else {
                    &active_files
                }
            } else {
                &active_files
            };

            let compile_res = tokio::task::block_in_place(|| {
                self.compile_once_with(
                    compile_filter,
                    SearchRenderer::new(),
                    !is_live_only,
                    only_theme.as_ref(),
                    only_width,
                )
            });

            if let Ok(changed_paths) = compile_res {
                let compiled_all_chapters = compile_filter.is_empty();
                let compiled_all_variants =
                    is_static_html || (only_theme.is_none() && only_width.is_none());

                if compiled_all_chapters && compiled_all_variants {
                    full_build_gen = vfs_generation;
                    compiled_variants.clear();
                } else {
                    let compiled_chapters: Vec<ImmutStr> = if compile_filter.is_empty() {
                        self.chapters
                            .iter()
                            .filter_map(|c| c.path.clone())
                            .collect()
                    } else {
                        compile_filter.keys().cloned().collect()
                    };
                    let themes_done: Vec<ImmutStr> = if is_static_html {
                        vec![ImmutStr::from("")]
                    } else if let Some(t) = &only_theme {
                        vec![t.clone()]
                    } else {
                        THEME_LIST.iter().map(|&t| ImmutStr::from(t)).collect()
                    };
                    for ch in compiled_chapters {
                        for th in &themes_done {
                            compiled_variants
                                .insert((ch.clone(), th.clone()), (vfs_generation, only_width));
                        }
                    }
                }

                if !changed_paths.is_empty() || meta_dirty {
                    let rev = latest_revision.fetch_add(1, Ordering::AcqRel) + 1;
                    let _ = tx.send(WatchSignal::Reload(ReloadPayload {
                        rev,
                        meta_changed: meta_dirty,
                        paths: changed_paths.into_iter().map(|p| p.to_string()).collect(),
                    }));
                }
            }
            finish(&mut world);
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ServeEvent {
    HoldPath {
        path: ImmutStr,
        inc: bool,
        theme: Option<ImmutStr>,
        width: Option<f64>,
    },
    ClientState {
        path: ImmutStr,
        theme: Option<ImmutStr>,
        width: Option<f64>,
    },
    ShadowFile {
        path: PathBuf,
        content: Option<String>,
        seq: Option<u64>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReloadPayload {
    pub rev: u64,
    pub meta_changed: bool,
    pub paths: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchSignal {
    Reload(ReloadPayload),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_chapters() -> Vec<ChapterItem> {
        vec![
            ChapterItem {
                title: "Intro".into(),
                path: Some("introduction.typ".into()),
            },
            ChapterItem {
                title: "Guide".into(),
                path: Some("guide/get started.typ".into()),
            },
        ]
    }

    #[test]
    fn resolves_root_and_index_html_to_first_chapter() {
        let chs = sample_chapters();
        assert_eq!(
            resolve_chapter_from_location(&chs, "/", "/").as_deref(),
            Some("introduction.typ")
        );
        assert_eq!(
            resolve_chapter_from_location(&chs, "/", "/index.html").as_deref(),
            Some("introduction.typ")
        );
        assert_eq!(
            resolve_chapter_from_location(&chs, "/shiroa/", "/shiroa/index.html").as_deref(),
            Some("introduction.typ")
        );
    }

    #[test]
    fn resolves_percent_encoded_and_prefixed_chapter_paths() {
        let chs = sample_chapters();
        assert_eq!(
            resolve_chapter_from_location(&chs, "/docs/", "/docs/guide/get%20started.html?rev=2")
                .as_deref(),
            Some("guide/get started.typ")
        );
        assert_eq!(
            resolve_chapter_from_location(&chs, "/", "/nonexistent.html"),
            None
        );
    }

    #[test]
    fn tracks_variant_freshness_across_theme_and_width() {
        let mut variants = BTreeMap::new();
        let ch = ImmutStr::from("introduction.typ");
        let light = ImmutStr::from("light");
        let ayu = ImmutStr::from("ayu");

        // Initial full build at gen 1 covers all themes and widths.
        assert!(variant_is_fresh(&variants, 1, 1, &ch, &light, Some(750.0)));
        assert!(variant_is_fresh(&variants, 1, 1, &ch, &ayu, Some(350.0)));

        // Live edit bumps vfs_gen to 2 and compiles only light @ 750.
        variants.insert((ch.clone(), light.clone()), (2, Some(750.0)));
        assert!(variant_is_fresh(&variants, 1, 2, &ch, &light, Some(750.0)));
        assert!(!variant_is_fresh(&variants, 1, 2, &ch, &light, Some(550.0)));
        assert!(!variant_is_fresh(&variants, 1, 2, &ch, &ayu, Some(750.0)));
    }
}
