// SPDX-License-Identifier: GPL-3.0-or-later
//! Files: browse the file systems of a rescued disk or memory card image
//! (FAT, exFAT, NTFS, ext) as a tree with each file's state, deleted files
//! included on request, search by name, a preview of the selected photo,
//! and copy a selection out into a new folder (docs/DISKFS.md). The image
//! and its map are only read.
//!
//! Provenance: original code over the app library's `diskfiles` module and
//! GTK4/libadwaita.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use adw::prelude::*;
use drivesalvage_appcore::diskfiles::{self, Copied, Copy, Pick, Scanned, State};
use drivesalvage_appcore::{human, images, Update};
use gtk::{gdk, gio, glib, pango};

use super::Page;
use crate::app::Ctx;
use crate::runner;
use crate::widgets::{self, End, JobPanel};

const IMAGES: &[(&str, &[&str])] = &[
    (
        "Disk images",
        &[
            "*.img", "*.IMG", "*.dd", "*.raw", "*.bin", "*.vhd", "*.vhdx", "*.VHD", "*.VHDX",
        ],
    ),
    ("All files", &["*"]),
];
const MAPS: &[(&str, &[&str])] = &[("Maps", &["*.map", "*.mapfile"]), ("All files", &["*"])];
const NO_MAP: &str = "None found: every byte counts as read";

#[derive(Default)]
struct St {
    image: Option<PathBuf>,
    map: Option<PathBuf>,
    job: Option<runner::Job>,
    last_out: Option<PathBuf>,
}

type Shared = Rc<RefCell<Option<Rc<Scanned>>>>;

fn node_of(o: &glib::Object) -> Option<usize> {
    o.downcast_ref::<glib::BoxedAnyObject>()
        .map(|b| *b.borrow::<usize>())
}

fn store_of(items: &[usize]) -> gio::ListStore {
    let s = gio::ListStore::new::<glib::BoxedAnyObject>();
    let objs: Vec<glib::BoxedAnyObject> = items
        .iter()
        .map(|&i| glib::BoxedAnyObject::new(i))
        .collect();
    s.extend_from_slice(&objs);
    s
}

/// The tree of `s`: volumes at the top, or the matches of `query` when
/// there is one.
fn tree_model(s: &Rc<Scanned>, deleted: bool, query: &str) -> gtk::TreeListModel {
    let roots = if query.trim().is_empty() {
        s.tree.roots.clone()
    } else {
        s.tree.search(query, deleted, diskfiles::SEARCH_MAX)
    };
    let s2 = s.clone();
    let m = gtk::TreeListModel::new(store_of(&roots), false, false, move |o| {
        let i = node_of(o)?;
        if !s2.tree.nodes[i].dir {
            return None;
        }
        let kids = s2.tree.children(i, deleted);
        (!kids.is_empty()).then(|| store_of(&kids).upcast())
    });
    if query.trim().is_empty() && roots.len() <= 4 {
        for pos in (0..roots.len()).rev() {
            if let Some(r) = m.child_row(pos as u32) {
                r.set_expanded(true);
            }
        }
    }
    m
}

/// The node shown by list item `item`.
fn bound(item: &glib::Object) -> Option<(gtk::ListItem, gtk::TreeListRow, usize)> {
    let li = item.downcast_ref::<gtk::ListItem>()?.clone();
    let row = li.item().and_downcast::<gtk::TreeListRow>()?;
    let i = row.item().and_then(|o| node_of(&o))?;
    Some((li, row, i))
}

fn name_column(cv: &gtk::ColumnView, shared: &Shared) {
    let fac = gtk::SignalListItemFactory::new();
    fac.connect_setup(|_, item| {
        let Some(li) = item.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let b = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        b.append(&gtk::Image::new());
        b.append(
            &gtk::Label::builder()
                .xalign(0.0)
                .ellipsize(pango::EllipsizeMode::Middle)
                .build(),
        );
        let exp = gtk::TreeExpander::new();
        exp.set_child(Some(&b));
        li.set_child(Some(&exp));
    });
    let shared = shared.clone();
    fac.connect_bind(move |_, item| {
        let Some((li, row, i)) = bound(item) else {
            return;
        };
        let Some(s) = shared.borrow().clone() else {
            return;
        };
        let n = &s.tree.nodes[i];
        let Some(exp) = li.child().and_downcast::<gtk::TreeExpander>() else {
            return;
        };
        exp.set_list_row(Some(&row));
        let Some(b) = exp.child().and_downcast::<gtk::Box>() else {
            return;
        };
        if let Some(img) = b.first_child().and_downcast::<gtk::Image>() {
            img.set_icon_name(Some(n.icon()));
        }
        if let Some(l) = b.last_child().and_downcast::<gtk::Label>() {
            // Search results show where they are.
            let text = if row.depth() == 0 && n.state != State::Volume {
                n.path.trim_start_matches('/').to_owned()
            } else {
                n.name.clone()
            };
            l.set_text(&text);
            let mut classes: Vec<&str> = Vec::new();
            if n.state == State::Volume {
                classes.push("heading");
            }
            if n.deleted || n.made_up {
                classes.push("dim-label");
            }
            l.set_css_classes(&classes);
            l.set_tooltip_text(Some(&if n.made_up {
                format!(
                    "{}: files the reader found without a folder (not a folder on the disk)",
                    n.name
                )
            } else if n.reconstructed {
                format!("{} (rebuilt from data no folder lists any more)", n.path)
            } else {
                n.path.clone()
            }));
        }
    });
    let c = gtk::ColumnViewColumn::new(Some("Name"), Some(fac));
    c.set_expand(true);
    c.set_resizable(true);
    cv.append_column(&c);
}

fn status_column(cv: &gtk::ColumnView, shared: &Shared) {
    let fac = gtk::SignalListItemFactory::new();
    fac.connect_setup(|_, item| {
        let Some(li) = item.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let b = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        b.append(&gtk::Image::new());
        b.append(
            &gtk::Label::builder()
                .xalign(0.0)
                .ellipsize(pango::EllipsizeMode::End)
                .build(),
        );
        li.set_child(Some(&b));
    });
    let shared = shared.clone();
    fac.connect_bind(move |_, item| {
        let Some((li, _, i)) = bound(item) else {
            return;
        };
        let Some(s) = shared.borrow().clone() else {
            return;
        };
        let n = &s.tree.nodes[i];
        let Some(b) = li.child().and_downcast::<gtk::Box>() else {
            return;
        };
        let (Some(img), Some(l)) = (
            b.first_child().and_downcast::<gtk::Image>(),
            b.last_child().and_downcast::<gtk::Label>(),
        ) else {
            return;
        };
        // Folders say nothing when all is well.
        let quiet = n.dir && n.state == State::Intact;
        let (text, tip) = if n.state == State::Volume {
            (n.detail.clone(), n.detail.clone())
        } else if quiet {
            (String::new(), String::new())
        } else {
            let mut tip = n.state.explain().to_owned();
            if !n.detail.is_empty() {
                tip.push_str(&format!("\n{}", n.detail));
            }
            (n.state.label().to_owned(), tip)
        };
        img.set_visible(!quiet && n.state != State::Volume);
        img.set_icon_name(Some(n.state.icon()));
        l.set_text(&text);
        l.set_css_classes(&n.state.class().into_iter().collect::<Vec<_>>());
        b.set_tooltip_text(Some(&tip).filter(|t| !t.is_empty()).map(|t| t.as_str()));
    });
    let c = gtk::ColumnViewColumn::new(Some("Status"), Some(fac));
    c.set_resizable(true);
    c.set_fixed_width(200);
    cv.append_column(&c);
}

fn text_column(
    cv: &gtk::ColumnView,
    shared: &Shared,
    title: &str,
    f: impl Fn(&diskfiles::Node) -> String + 'static,
) {
    let fac = gtk::SignalListItemFactory::new();
    fac.connect_setup(|_, item| {
        if let Some(li) = item.downcast_ref::<gtk::ListItem>() {
            li.set_child(Some(&gtk::Label::builder().xalign(1.0).build()));
        }
    });
    let shared = shared.clone();
    fac.connect_bind(move |_, item| {
        let Some((li, _, i)) = bound(item) else {
            return;
        };
        let Some(s) = shared.borrow().clone() else {
            return;
        };
        if let Some(l) = li.child().and_downcast::<gtk::Label>() {
            l.set_text(&f(&s.tree.nodes[i]));
        }
    });
    let c = gtk::ColumnViewColumn::new(Some(title), Some(fac));
    c.set_resizable(true);
    cv.append_column(&c);
}

/// `t` scaled down (box filter) to fit `max_w`×`max_h`, so that the
/// preview's natural size stays small.
fn thumbnail(t: &gdk::Texture, max_w: usize, max_h: usize) -> gdk::Texture {
    let (w, h) = (t.width().max(1) as usize, t.height().max(1) as usize);
    let k = (max_w as f64 / w as f64).min(max_h as f64 / h as f64);
    if k >= 1.0 {
        return t.clone();
    }
    let (tw, th) = (
        ((w as f64 * k) as usize).max(1),
        ((h as f64 * k) as usize).max(1),
    );
    // Premultiplied BGRA (Cairo's ARGB32 on little-endian machines).
    let mut src = vec![0u8; w * h * 4];
    t.download(&mut src, w * 4);
    let mut dst = vec![0u8; tw * th * 4];
    for y in 0..th {
        let (y0, y1) = (y * h / th, ((y + 1) * h / th).max(y * h / th + 1));
        for x in 0..tw {
            let (x0, x1) = (x * w / tw, ((x + 1) * w / tw).max(x * w / tw + 1));
            let mut acc = [0u32; 4];
            for sy in y0..y1 {
                for sx in x0..x1 {
                    let p = (sy * w + sx) * 4;
                    for (a, &s) in acc.iter_mut().zip(&src[p..p + 4]) {
                        *a += s as u32;
                    }
                }
            }
            let n = ((y1 - y0) * (x1 - x0)) as u32;
            let q = (y * tw + x) * 4;
            for (d, a) in dst[q..q + 4].iter_mut().zip(acc) {
                *d = (a / n) as u8;
            }
        }
    }
    gdk::MemoryTexture::new(
        tw as i32,
        th as i32,
        gdk::MemoryFormat::B8g8r8a8Premultiplied,
        &glib::Bytes::from_owned(dst),
        tw * 4,
    )
    .upcast()
}

/// The nodes of the selected rows.
fn selected(sel: &gtk::MultiSelection) -> Vec<usize> {
    let bs = sel.selection();
    (0..bs.size().min(u32::MAX as u64) as u32)
        .filter_map(|k| {
            sel.item(bs.nth(k))
                .and_downcast::<gtk::TreeListRow>()
                .and_then(|r| r.item())
                .and_then(|o| node_of(&o))
        })
        .collect()
}

pub fn page(ctx: &Ctx) -> Page {
    let (scroll, body) = widgets::page_body();
    widgets::intro(
        &body,
        "Files",
        "See the files of a rescued disk or memory card and copy them out: photos, documents, whole \
         folders, and deleted files that can still be recovered. Reads FAT, exFAT, NTFS and Linux ext \
         file systems. The image and its map are only read; copies go into a new folder.",
    );
    let st = Rc::new(RefCell::new(St::default()));
    let shared: Shared = Rc::default();

    let files = adw::PreferencesGroup::builder().title("Image").build();
    let image_row = adw::ActionRow::builder()
        .use_markup(false)
        .title("Image")
        .subtitle("A disk or memory card image from a rescue (raw, VHD or VHDX)")
        .build();
    let image_btn = widgets::button("Choose…", None);
    image_btn.set_valign(gtk::Align::Center);
    image_row.add_suffix(&image_btn);
    let map_row = adw::ActionRow::builder()
        .use_markup(false)
        .title("Map")
        .subtitle("Found next to the image; it tells which parts could not be read")
        .build();
    let map_btn = widgets::button("Choose…", None);
    map_btn.set_valign(gtk::Align::Center);
    map_row.add_suffix(&map_btn);
    let search_parts = adw::SwitchRow::builder()
        .title("Search for lost partitions")
        .subtitle("For a wiped or damaged partition table; done anyway when nothing else is found")
        .build();
    files.add(&image_row);
    files.add(&map_row);
    files.add(&search_parts);
    body.append(&files);

    let read = widgets::button("_Read Files", Some("suggested-action"));
    read.set_tooltip_text(Some("Ctrl+Return"));
    body.append(&widgets::button_row(&[&read]));
    let panel = JobPanel::new();
    body.append(&panel.root);

    // The result: summary, filters, the tree with a preview, actions.
    let result = gtk::Box::new(gtk::Orientation::Vertical, 8);
    result.set_visible(false);
    // (The summary is the job panel's verdict.)
    let notes = widgets::label("", &["dim-label"]);
    result.append(&notes);
    let bar = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    let find = gtk::SearchEntry::builder()
        .placeholder_text("Search file names")
        .hexpand(true)
        .build();
    find.update_property(&[gtk::accessible::Property::Label("Search file names")]);
    bar.append(&find);
    let show_deleted = gtk::Switch::builder().valign(gtk::Align::Center).build();
    let sd_label = gtk::Label::with_mnemonic("Show _deleted files");
    sd_label.set_mnemonic_widget(Some(&show_deleted));
    bar.append(&sd_label);
    bar.append(&show_deleted);
    result.append(&bar);

    let selection = gtk::MultiSelection::new(None::<gio::ListModel>);
    let cv = gtk::ColumnView::new(Some(selection.clone()));
    cv.add_css_class("data-table");
    cv.update_property(&[gtk::accessible::Property::Label("Files and their state")]);
    name_column(&cv, &shared);
    status_column(&cv, &shared);
    text_column(&cv, &shared, "Size", |n| {
        n.size
            .filter(|_| !n.dir)
            .map(human::bytes)
            .unwrap_or_default()
    });
    text_column(&cv, &shared, "Modified", |n| {
        n.mtime
            .as_deref()
            .map(|t| t.replacen('T', " ", 1).chars().take(16).collect())
            .unwrap_or_default()
    });
    let tree_scroll = gtk::ScrolledWindow::builder()
        .min_content_height(420)
        .hexpand(true)
        .child(&cv)
        .css_classes(["card"])
        .build();
    let preview = gtk::Picture::builder()
        .content_fit(gtk::ContentFit::Contain)
        .width_request(160)
        .height_request(120)
        .build();
    preview.update_property(&[gtk::accessible::Property::Label(
        "Preview of the selected photo",
    )]);
    let preview_caption = widgets::label("", &["caption", "dim-label"]);
    // The preview goes under the tree, which keeps the full width.
    let preview_box = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    preview_box.append(&preview);
    preview_caption.set_valign(gtk::Align::Center);
    preview_caption.set_wrap(false);
    preview_box.append(&preview_caption);
    preview_box.set_halign(gtk::Align::Start);
    preview_box.set_visible(false);
    result.append(&tree_scroll);
    result.append(&preview_box);
    let chosen = widgets::label(
        "Select files or folders (Ctrl or Shift for more), then copy them out.",
        &["dim-label"],
    );
    result.append(&chosen);
    let copy_sel = widgets::button("Copy _Selected…", Some("suggested-action"));
    copy_sel.set_sensitive(false);
    let copy_all = widgets::button("Copy _Everything…", None);
    let open_out = widgets::button("Open _Folder", None);
    open_out.set_visible(false);
    result.append(&widgets::button_row(&[&copy_sel, &copy_all, &open_out]));
    body.append(&result);

    // Rebuild the tree after a new scan, the deleted switch or the search.
    let rebuild = {
        let (shared, selection, show_deleted, find) = (
            shared.clone(),
            selection.clone(),
            show_deleted.clone(),
            find.clone(),
        );
        Rc::new(move || {
            let s = shared.borrow().clone();
            match s {
                Some(s) => {
                    let m = tree_model(&s, show_deleted.is_active(), &find.text());
                    selection.set_model(Some(&m));
                }
                None => selection.set_model(None::<&gio::ListModel>),
            }
        })
    };
    {
        let r = rebuild.clone();
        show_deleted.connect_active_notify(move |_| r());
        let r = rebuild.clone();
        find.connect_search_changed(move |_| r());
    }

    // The selection: the copy button, and a preview of a single photo.
    let generation = Rc::new(Cell::new(0u64));
    {
        let (shared, st, copy_sel, chosen, preview, preview_caption, preview_box, generation) = (
            shared.clone(),
            st.clone(),
            copy_sel.clone(),
            chosen.clone(),
            preview.clone(),
            preview_caption.clone(),
            preview_box.clone(),
            generation.clone(),
        );
        selection.connect_selection_changed(move |sel, _, _| {
            let nodes = selected(sel);
            copy_sel.set_sensitive(!nodes.is_empty() && st.borrow().job.is_none());
            let Some(s) = shared.borrow().clone() else {
                return;
            };
            chosen.set_text(&match nodes.len() {
                0 => "Select files or folders (Ctrl or Shift for more), then copy them out.".into(),
                1 => format!("Selected: {}", s.tree.nodes[nodes[0]].path),
                k => format!("{k} selected"),
            });
            generation.set(generation.get() + 1);
            let photo = match nodes.as_slice() {
                [i] => {
                    let n = &s.tree.nodes[*i];
                    (n.is_photo() && matches!(n.state, State::Intact | State::Good))
                        .then_some(n.entry)
                        .flatten()
                        .map(|e| (n.name.clone(), n.size, e))
                }
                _ => None,
            };
            let Some((name, size, eref)) = photo else {
                preview_box.set_visible(false);
                return;
            };
            let Some(entry) = diskfiles::entry(&s.volumes, eref).cloned() else {
                return;
            };
            let vol = s.volumes[eref.volume].clone();
            let (image, map) = (s.image.clone(), s.map.clone());
            let (preview, caption, pbox, generation) = (
                preview.clone(),
                preview_caption.clone(),
                preview_box.clone(),
                generation.clone(),
            );
            let mine = generation.get();
            runner::background(
                move || diskfiles::preview(&image, map.as_deref(), &vol, &entry),
                move |r| {
                    if generation.get() != mine {
                        return;
                    }
                    let tex = r
                        .ok()
                        .and_then(|b| gdk::Texture::from_bytes(&glib::Bytes::from_owned(b)).ok());
                    match tex {
                        Some(t) => {
                            preview.set_paintable(Some(&thumbnail(&t, 160, 120)));
                            caption.set_text(&format!(
                                "{name}\n{} · {}×{}",
                                size.map(human::bytes).unwrap_or_default(),
                                t.width(),
                                t.height()
                            ));
                            pbox.set_visible(true);
                        }
                        None => pbox.set_visible(false),
                    }
                },
            );
        });
    }

    let refresh = {
        let (st, read) = (st.clone(), read.clone());
        Rc::new(move || {
            let s = st.borrow();
            read.set_sensitive(s.job.is_none() && s.image.is_some());
        })
    };
    refresh();
    let set_map = {
        let (st, map_row) = (st.clone(), map_row.clone());
        Rc::new(move |m: Option<PathBuf>| {
            map_row.set_subtitle(
                &m.as_ref()
                    .map_or(NO_MAP.into(), |m| m.display().to_string()),
            );
            st.borrow_mut().map = m;
        })
    };
    let set_image = {
        let (st, image_row, set_map, refresh) = (
            st.clone(),
            image_row.clone(),
            set_map.clone(),
            refresh.clone(),
        );
        Rc::new(move |p: PathBuf| {
            image_row.set_subtitle(&p.display().to_string());
            set_map(images::find_map(&p).or_else(|| drivesalvage::disk::find_map(&p)));
            st.borrow_mut().image = Some(p);
            refresh();
        })
    };
    {
        let (ctx2, set_image) = (ctx.clone(), set_image.clone());
        image_btn.connect_clicked(move |_| {
            let set_image = set_image.clone();
            widgets::choose_file(&ctx2.window, "Disk image", IMAGES, move |p| set_image(p));
        });
        let (ctx3, set_map) = (ctx.clone(), set_map.clone());
        map_btn.connect_clicked(move |_| {
            let set_map = set_map.clone();
            widgets::choose_file(&ctx3.window, "Map", MAPS, move |p| set_map(Some(p)));
        });
    }

    let show = {
        let (shared, result, notes, rebuild, show_deleted, find, open_out) = (
            shared.clone(),
            result.clone(),
            notes.clone(),
            rebuild.clone(),
            show_deleted.clone(),
            find.clone(),
            open_out.clone(),
        );
        Rc::new(move |s: Scanned| {
            notes.set_text(&s.notes.join("\n"));
            let any = !s.empty;
            *shared.borrow_mut() = Some(Rc::new(s));
            show_deleted.set_sensitive(any);
            find.set_sensitive(any);
            open_out.set_visible(false);
            rebuild();
            result.set_visible(true);
        })
    };

    let run_scan = {
        let (ctx, st, panel, refresh, show, search_parts, result, shared) = (
            ctx.clone(),
            st.clone(),
            panel.clone(),
            refresh.clone(),
            show.clone(),
            search_parts.clone(),
            result.clone(),
            shared.clone(),
        );
        Rc::new(move || {
            let (image, map) = {
                let s = st.borrow();
                if s.job.is_some() {
                    return;
                }
                let Some(i) = s.image.clone() else { return };
                (i, s.map.clone())
            };
            let search = search_parts.is_active();
            panel.start("Reading the partitions and file systems…");
            result.set_visible(false);
            *shared.borrow_mut() = None;
            let (panel2, panel3, st2, refresh2, show2) = (
                panel.clone(),
                panel.clone(),
                st.clone(),
                refresh.clone(),
                show.clone(),
            );
            let job = runner::job(
                &ctx,
                "Read files",
                move |stop, update| diskfiles::scan(&image, map.as_deref(), search, stop, update),
                move |u| match u {
                    Update::Step(s) => panel2.step(&s),
                    Update::Fraction(Some(f), t) => panel2.fraction(f, &t),
                    Update::Fraction(None, t) => panel2.busy(&t),
                    _ => {}
                },
                move |r: &drivesalvage_appcore::Result<Scanned>| {
                    st2.borrow_mut().job = None;
                    let summary = match r {
                        Ok(s) => {
                            panel3.finish(
                                if s.empty { End::Stopped } else { End::Clean },
                                &s.summary,
                            );
                            show2(s.clone());
                            s.summary.clone()
                        }
                        Err(e) => {
                            let e = human::error(e);
                            panel3.finish(End::Stopped, &e);
                            e
                        }
                    };
                    refresh2();
                    summary
                },
            );
            st.borrow_mut().job = Some(job);
            refresh();
        })
    };
    {
        let r = run_scan.clone();
        read.connect_clicked(move |_| r());
    }

    // Copy the chosen rows (or everything) into a new or empty folder.
    let run_copy = {
        let (ctx, st, shared, panel, selection, show_deleted, open_out, refresh) = (
            ctx.clone(),
            st.clone(),
            shared.clone(),
            panel.clone(),
            selection.clone(),
            show_deleted.clone(),
            open_out.clone(),
            refresh.clone(),
        );
        Rc::new(move |everything: bool, out: PathBuf| {
            let Some(s) = shared.borrow().clone() else {
                return;
            };
            if st.borrow().job.is_some() {
                return;
            }
            let picks: Vec<Pick> = if everything {
                s.tree
                    .roots
                    .iter()
                    .map(|&i| Pick::of(&s.tree.nodes[i]))
                    .collect()
            } else {
                selected(&selection)
                    .into_iter()
                    .map(|i| Pick::of(&s.tree.nodes[i]))
                    .collect()
            };
            if picks.is_empty() {
                ctx.toast("Select files or folders first");
                return;
            }
            let c = Copy {
                image: s.image.clone(),
                map: s.map.clone(),
                volumes: s.volumes.clone(),
                picks,
                deleted: show_deleted.is_active(),
                out,
            };
            panel.start("Copying the files out…");
            let (panel2, panel3, st2, open_out2, refresh2) = (
                panel.clone(),
                panel.clone(),
                st.clone(),
                open_out.clone(),
                refresh.clone(),
            );
            let job = runner::job(
                &ctx,
                "Copy files out",
                move |stop, update| diskfiles::copy(&c, stop, update),
                move |u| match u {
                    Update::Step(s) => panel2.step(&s),
                    Update::Fraction(Some(f), t) => panel2.fraction(f, &t),
                    Update::Fraction(None, t) => panel2.busy(&t),
                    _ => {}
                },
                move |r: &drivesalvage_appcore::Result<Copied>| {
                    st2.borrow_mut().job = None;
                    let summary = match r {
                        Ok(c) => {
                            let end = if c.cancelled || !c.errors.is_empty() {
                                End::Stopped
                            } else {
                                End::of(c.damaged == 0)
                            };
                            panel3.finish(end, &c.verdict);
                            let mut lines = vec![format!("Saved in {}", c.out.display())];
                            lines.extend(c.errors.iter().take(5).cloned());
                            panel3.step(&lines.join("\n"));
                            st2.borrow_mut().last_out = Some(c.out.clone());
                            open_out2.set_visible(true);
                            c.verdict.clone()
                        }
                        Err(e) => {
                            let e = human::error(e);
                            panel3.finish(End::Stopped, &e);
                            e
                        }
                    };
                    refresh2();
                    summary
                },
            );
            st.borrow_mut().job = Some(job);
            refresh();
        })
    };
    let ask_copy = {
        let (ctx, shared, run_copy) = (ctx.clone(), shared.clone(), run_copy.clone());
        Rc::new(move |everything: bool| {
            let Some(s) = shared.borrow().clone() else {
                return;
            };
            let start = s.image.parent().map(Path::to_path_buf);
            let (ctx2, run_copy) = (ctx.clone(), run_copy.clone());
            widgets::choose_folder_in(
                &ctx.window,
                "Copy the files into (a new or empty folder)",
                start.as_deref(),
                move |p| {
                    let empty = std::fs::read_dir(&p)
                        .map(|mut d| d.next().is_none())
                        .unwrap_or(true);
                    if !empty {
                        ctx2.toast("Choose a new or empty folder: nothing is replaced");
                        return;
                    }
                    run_copy(everything, p);
                },
            );
        })
    };
    {
        let a = ask_copy.clone();
        copy_sel.connect_clicked(move |_| a(false));
        let a = ask_copy.clone();
        copy_all.connect_clicked(move |_| a(true));
        let (ctx2, st2) = (ctx.clone(), st.clone());
        open_out.connect_clicked(move |_| {
            if let Some(o) = &st2.borrow().last_out {
                widgets::open_path(&ctx2, o);
            }
        });
    }

    // The Disk rescue page's Browse Files button.
    {
        let (set_image, run_scan) = (set_image.clone(), run_scan.clone());
        ctx.on_open_with("files", move |p: &Path| {
            set_image(p.to_owned());
            run_scan();
        });
    }
    // Screenshots: DRIVESALVAGE_UI_FILES_IMAGE reads an image at start;
    // _DELETED=1 shows deleted files, _EXPAND (comma-separated paths)
    // opens folders and _SELECT selects a row once the tree is there.
    if let Some(p) = std::env::var_os("DRIVESALVAGE_UI_FILES_IMAGE") {
        set_image(PathBuf::from(p));
        if std::env::var_os("DRIVESALVAGE_UI_FILES_DELETED").is_some() {
            show_deleted.set_active(true);
        }
        run_scan();
        let (selection, shared) = (selection.clone(), shared.clone());
        let expand = std::env::var("DRIVESALVAGE_UI_FILES_EXPAND").unwrap_or_default();
        let select = std::env::var("DRIVESALVAGE_UI_FILES_SELECT").ok();
        glib::timeout_add_local(std::time::Duration::from_millis(250), move || {
            let Some(s) = shared.borrow().clone() else {
                return glib::ControlFlow::Continue;
            };
            let Some(m) = selection.model().and_downcast::<gtk::TreeListModel>() else {
                return glib::ControlFlow::Continue;
            };
            let path_at = |pos: u32| {
                m.item(pos)
                    .and_downcast::<gtk::TreeListRow>()
                    .and_then(|r| r.item())
                    .and_then(|o| node_of(&o))
                    .map(|i| s.tree.nodes[i].path.clone())
            };
            let mut pos = 0;
            while pos < m.n_items() {
                if path_at(pos).is_some_and(|p| expand.split(',').any(|e| e == p)) {
                    if let Some(r) = m.item(pos).and_downcast::<gtk::TreeListRow>() {
                        r.set_expanded(true);
                    }
                }
                pos += 1;
            }
            if let Some(want) = &select {
                if let Some(p) = (0..m.n_items()).find(|&p| path_at(p).as_deref() == Some(want)) {
                    selection.select_item(p, true);
                }
            }
            glib::ControlFlow::Break
        });
    }

    let mut p = Page::new("files", "Files", "folder-open-symbolic", scroll);
    {
        let r = run_scan.clone();
        p.start = Some(Box::new(move || r()));
    }
    let cancel = {
        let (st, panel) = (st.clone(), panel.clone());
        Rc::new(move || {
            if let Some(j) = &st.borrow().job {
                j.cancel();
                panel.cancelling();
            }
        })
    };
    {
        let c = cancel.clone();
        panel.cancel.connect_clicked(move |_| c());
    }
    p.cancel = Some(Box::new(move || cancel()));
    p
}
