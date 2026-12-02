use std::{collections::BTreeMap, net::SocketAddr, path::PathBuf};

use ::typst::foundations::Bytes;
use reflexo_typst::{
    path::{unix_slash, PathClean},
    vfs::{notify::NotifyMessage, FileSnapshot, FilesystemEvent, FsProvider},
    watch_deps, ImmutStr, TypstSystemWorld, WorldDeps,
};
use tokio::sync::{broadcast, mpsc};

use crate::{
    args::MetaSource, project::Project, render::SearchRenderer, tui, tui_hint, tui_info,
    utils::make_absolute,
};

impl Project {
    fn apply_hold_path(
        &self,
        active_files: &mut BTreeMap<ImmutStr, usize>,
        path: ImmutStr,
        inc: bool,
    ) -> bool {
        let path = if path.as_ref() == "/" || path.is_empty() {
            if let Some(path) = self.chapters.first().and_then(|f| f.path.clone()) {
                path
            } else {
                return false;
            }
        } else if path.ends_with(".html") {
            let path = path.trim_start_matches('/');
            let typ_path = PathBuf::from(path);
            unix_slash(&typ_path.with_extension("typ")).into()
        } else {
            path
        };

        let mut changed = false;
        if inc {
            *active_files.entry(path).or_insert_with(|| {
                changed = true;
                0
            }) += 1;
        } else {
            match active_files.entry(path) {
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
        changed
    }

    pub(crate) async fn watch(
        &mut self,
        // active_set: Arc<Mutex<HashMap<ImmutStr, usize>>>,
        mut hb_rx: mpsc::UnboundedReceiver<ServeEvent>,
        tx: broadcast::Sender<WatchSignal>,
        addr: Option<SocketAddr>,
    ) {
        let _ = self.build();
        let (dep_tx, dep_rx) = mpsc::unbounded_channel();
        let (fs_tx, mut fs_rx) = mpsc::unbounded_channel();
        tokio::spawn(watch_deps(dep_rx, move |event| {
            fs_tx.send(event).unwrap();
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

            let mut is_heartbeat = false;
            let mut is_live_edit = false;
            match event {
                WatchEvent::Fs(event) => {
                    self.tr.reset_snapshot();
                    self.tr.universe_mut().increment_revision(|verse| {
                        verse.vfs().notify_fs_event(event);
                    });

                    let _ = tui::clear();
                    let _ = self.build_meta();

                    snap = self.tr.snapshot();
                    world = snap.world.clone();
                }
                WatchEvent::Serve(ServeEvent::HoldPath(path, inc, theme)) => {
                    is_heartbeat = true;
                    if let Some(theme) = theme {
                        active_theme = Some(theme);
                    }
                    if !self.apply_hold_path(&mut active_files, path, inc) {
                        // No changes, skip recompilation
                        continue;
                    }

                    let _ = tui::clear();
                    tui_info!("Recompiling changed chapters: {active_files:?}");

                    let _ = self.build_meta();
                }
                WatchEvent::Serve(ServeEvent::ShadowFile { path, content }) => {
                    is_live_edit = true;
                    // Coalesce any queued shadow updates so rapid typing jumps to the latest text.
                    let mut pending_shadows: BTreeMap<PathBuf, Option<String>> = BTreeMap::new();
                    pending_shadows.insert(make_absolute(&path).clean(), content);
                    while let Ok(ev) = hb_rx.try_recv() {
                        match ev {
                            ServeEvent::ShadowFile { path, content } => {
                                pending_shadows.insert(make_absolute(&path).clean(), content);
                            }
                            ServeEvent::HoldPath(p, inc, theme) => {
                                if let Some(theme) = theme {
                                    active_theme = Some(theme);
                                }
                                self.apply_hold_path(&mut active_files, p, inc);
                            }
                        }
                    }

                    let mut matching_fids = Vec::new();
                    world.iter_dependencies(&mut |dep| {
                        if let Ok(x) = world.file_path(dep).and_then(|e| e.to_err()) {
                            let dep_path = make_absolute(&x).clean();
                            if pending_shadows.contains_key(&dep_path) {
                                matching_fids.push((dep_path, dep));
                            }
                        }
                    });

                    let mut meta_dirty = matches!(self.meta_source, MetaSource::Outline);
                    self.tr.reset_snapshot();
                    self.tr.universe_mut().increment_revision(|verse| {
                        let mut vfs = verse.vfs();
                        let _ = vfs.change_view();
                        for (abs_path, maybe_text) in &pending_shadows {
                            if abs_path.file_name().is_some_and(|n| n == "book.typ") {
                                meta_dirty = true;
                            }
                            match maybe_text {
                                Some(text) => {
                                    let snap =
                                        FileSnapshot::from(Ok(Bytes::from_string(text.clone())));
                                    let _ = vfs.map_shadow(abs_path, snap.clone());
                                    for (dep_path, fid) in &matching_fids {
                                        if dep_path == abs_path {
                                            let _ = vfs.map_shadow_by_id(*fid, snap.clone());
                                        }
                                    }
                                }
                                None => {
                                    let _ = vfs.unmap_shadow(abs_path);
                                    for (dep_path, fid) in &matching_fids {
                                        if dep_path == abs_path {
                                            vfs.remove_shadow_by_id(*fid);
                                        }
                                    }
                                }
                            }
                        }
                    });

                    let _ = tui::clear();
                    if meta_dirty {
                        let _ = self.build_meta();
                    }

                    snap = self.tr.snapshot();
                    world = snap.world.clone();
                }
            }

            let only_theme = if is_live_edit {
                active_theme.as_ref()
            } else {
                None
            };
            let compile_res = self.compile_once_with(
                &active_files,
                SearchRenderer::new(),
                !is_live_edit,
                only_theme,
            );

            if !is_heartbeat && compile_res.is_ok() {
                let _ = tx.send(WatchSignal::Reload);
            }
            finish(&mut world);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServeEvent {
    HoldPath(ImmutStr, bool, Option<ImmutStr>),
    ShadowFile {
        path: PathBuf,
        content: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchSignal {
    Reload,
}
