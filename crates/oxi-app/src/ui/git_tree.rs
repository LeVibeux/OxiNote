//! "Contrôle de source" side panel: changed files as a tree, what a push
//! would send and a pull would bring, and the commit graph. The logic lives
//! in [`crate::git_sync`].

use std::sync::Arc;

use eframe::egui::{self, Align2, Color32, FontId, Pos2, Rect, RichText, Sense, Stroke, Vec2};

use super::explorer_ui::icon_button;
use super::git_ui::{GIT_BRANCH, green, red, warning_color};
use super::icons;
use super::theme::Palette;
use crate::git_backup::{Availability, format_timestamp, relative_time, unix_now};
use crate::git_sync::{
    ChangeKind, DiffOf, FileChange, GraphCommit, GraphRow, RefKind, Snapshot, SyncOp, TreeRow,
    file_tree,
};
use crate::state::AppState;

const ARROW_DOWN: &str = "\u{e03e}";
const ARROW_UP: &str = "\u{e08e}";
const ARROWS_CLOCKWISE: &str = "\u{e094}";
const CLOUD_ARROW_DOWN: &str = "\u{e1ac}";
const CLOUD_ARROW_UP: &str = "\u{e1ae}";

const FILE_ROW: f32 = 22.0;
const COMMIT_ROW: f32 = 38.0;
const LANE: f32 = 11.0;
/// Lanes further right are drawn on the last one.
const MAX_LANES: usize = 7;

/// What the user asked for, applied once the panel is drawn.
enum Act {
    Sync(SyncOp),
    Commit,
    AddRemote,
    RemoveRemote,
    Cancel,
    Settings,
    ToggleDir(String),
    ToggleCommit(usize),
    Open(FileChange),
    Diff(FileChange, DiffOf),
}

fn apply(state: &mut AppState, snap: Option<&Snapshot>, act: Act) {
    match act {
        Act::Sync(op) => state.git_sync(op),
        Act::Commit => state.git_backup_now(),
        Act::AddRemote => state.git_add_remote(),
        Act::RemoveRemote => state.git_remove_remote(),
        Act::Cancel => state.git_cancel(),
        Act::Settings => state.open_settings(crate::workbench::SettingsPage::GitBackup),
        Act::ToggleDir(key) => {
            if !state.git.sync.collapsed.remove(&key) {
                state.git.sync.collapsed.insert(key);
            }
        }
        Act::ToggleCommit(i) => {
            if let Some(c) = snap.and_then(|s| s.commits.get(i)) {
                state.git_toggle_commit(c);
            }
        }
        Act::Open(file) => state.git_open_file(&file),
        Act::Diff(file, of) => state.git_show_diff(file, of),
    }
}

pub fn source_control_pane(ui: &mut egui::Ui, state: &mut AppState) {
    let pal = Palette::of(ui.ctx());
    let hint = |ui: &mut egui::Ui, text: &str| {
        ui.label(RichText::new(text).color(pal.muted));
    };
    if state.vault.root().is_none() {
        hint(ui, "Ce vault n'est pas sur le disque : pas de Git.");
        return;
    }
    match state.git.avail {
        Availability::Missing => {
            hint(ui, "Git est introuvable sur cet ordinateur.");
            return;
        }
        Availability::Unknown => {
            hint(ui, "Recherche de Git…");
            return;
        }
        Availability::Ready => {}
    }
    if state.git.repo.is_none()
        && let Some(e) = &state.git.init_error
    {
        ui.label(RichText::new(e).small().color(red(ui)));
        return;
    }
    if state.git.repo.is_none() {
        hint(ui, "Ce vault n'est pas un dépôt Git.");
        if ui.button("Initialiser la sauvegarde Git…").clicked() {
            apply(state, None, Act::Settings);
        }
        return;
    }
    state.git_request_snapshot();
    let snap = state.git.sync.snap.clone();
    let mut acts = Vec::new();
    match &snap {
        Some(s) => {
            header(ui, state, s, &mut acts);
            ui.separator();
            egui::ScrollArea::vertical()
                .id_salt("git-source-control")
                .auto_shrink([false, false])
                .show(ui, |ui| sections(ui, state, s, &mut acts));
        }
        None => match &state.git.sync.read_error {
            Some(e) => {
                ui.label(RichText::new(e).small().color(red(ui)));
            }
            None => hint(ui, "Lecture du dépôt…"),
        },
    }
    for a in acts {
        apply(state, snap.as_deref(), a);
    }
}

// ---------------------------------------------------------------------------
// Header: branch, exchanges with the remote, commit
// ---------------------------------------------------------------------------

fn header(ui: &mut egui::Ui, state: &mut AppState, s: &Arc<Snapshot>, acts: &mut Vec<Act>) {
    let pal = Palette::of(ui.ctx());
    let busy = state.git.is_busy() || s.blocked.is_some();
    let (ahead, behind) = (s.outgoing.len(), s.incoming.len());
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 2.0;
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if s.remote.name.is_some() {
                ui.add_enabled_ui(!busy, |ui| {
                    let push = format!("Push : envoyer {ahead} commit(s)");
                    if icon_button(ui, CLOUD_ARROW_UP, &push, ahead > 0).clicked() {
                        acts.push(Act::Sync(SyncOp::Push));
                    }
                    let pull = format!("Pull : recevoir {behind} commit(s)");
                    if icon_button(ui, CLOUD_ARROW_DOWN, &pull, behind > 0).clicked() {
                        acts.push(Act::Sync(SyncOp::Pull));
                    }
                    let fetch = "Vérifier s'il y a du nouveau sur le distant (fetch)";
                    if icon_button(ui, ARROWS_CLOCKWISE, fetch, false).clicked() {
                        acts.push(Act::Sync(SyncOp::Fetch));
                    }
                });
            }
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                ui.label(icons::text(GIT_BRANCH, 15.0).color(pal.accent));
                let branch = s.remote.branch.as_deref().unwrap_or("HEAD détachée");
                ui.add(
                    egui::Label::new(RichText::new(branch).strong().color(pal.strong)).truncate(),
                )
                .on_hover_text(match s.remote.label() {
                    Some(l) => format!("{branch} ⇄ {l}"),
                    None => format!("{branch} (dépôt local)"),
                });
            });
        });
    });
    if let Some(info) = state.git.repo.as_ref().filter(|i| i.is_nested()) {
        ui.label(
            RichText::new("Dépôt dans un dossier parent")
                .small()
                .color(warning_color()),
        )
        .on_hover_text(format!(
            "Les commits ne contiennent que le vault (« {} »), mais pull et push concernent \
                 tout le dépôt.",
            info.prefix
        ));
    }

    ui.add(
        egui::TextEdit::multiline(&mut state.git.sync.message)
            .id_salt("git-commit-message")
            .desired_rows(1)
            .desired_width(f32::INFINITY)
            .hint_text("Message du commit"),
    )
    .on_hover_text("Vide : le modèle des réglages est utilisé");
    ui.horizontal(|ui| {
        let can_commit = !busy && !s.changes.is_empty();
        if ui
            .add_enabled(can_commit, egui::Button::new("Commit"))
            .on_hover_text("Enregistrer toutes les modifications dans un commit")
            .clicked()
        {
            acts.push(Act::Commit);
        }
        if s.remote.name.is_some()
            && ui
                .add_enabled(!busy, egui::Button::new("Synchroniser"))
                .on_hover_text("Commit, puis pull, puis push")
                .clicked()
        {
            acts.push(Act::Sync(SyncOp::Sync));
        }
    });
    if let Some(op) = state.git.sync.op {
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label(RichText::new(op.progress()).small().color(pal.muted));
            if ui.small_button("Annuler").clicked() {
                acts.push(Act::Cancel);
            }
        });
    }
    if let Some(why) = &s.blocked {
        ui.label(RichText::new(why).small().color(warning_color()));
    }
    let sync = &state.git.sync;
    for e in [&sync.error, &sync.read_error].into_iter().flatten() {
        ui.label(RichText::new(e).small().color(red(ui)));
    }
    if s.remote.name.is_none() {
        ui.add_space(4.0);
        ui.label(
            RichText::new("Dépôt local. Pour activer pull et push, ajoute un dépôt distant vide :")
                .small()
                .color(pal.muted),
        );
        ui.add(
            egui::TextEdit::singleline(&mut state.git.sync.remote_url)
                .id_salt("git-remote-url")
                .desired_width(f32::INFINITY)
                .hint_text("git@github.com:moi/vault.git"),
        );
        let ready = !busy && !state.git.sync.remote_url.trim().is_empty();
        if ui
            .add_enabled(ready, egui::Button::new("Ajouter le distant"))
            .clicked()
        {
            acts.push(Act::AddRemote);
        }
    }
}

// ---------------------------------------------------------------------------
// Sections
// ---------------------------------------------------------------------------

fn section(
    ui: &mut egui::Ui,
    id: &str,
    title: String,
    open: bool,
    body: impl FnOnce(&mut egui::Ui),
) {
    egui::CollapsingHeader::new(RichText::new(title).strong().size(12.5))
        .id_salt(id)
        .default_open(open)
        .show_unindented(ui, body);
}

fn sections(ui: &mut egui::Ui, state: &AppState, s: &Snapshot, acts: &mut Vec<Act>) {
    let pal = Palette::of(ui.ctx());
    ui.spacing_mut().item_spacing.y = 1.0;
    let title = format!("Modifications ({})", s.changes.len());
    section(ui, "git-changes", title, true, |ui| {
        if s.changes.is_empty() {
            ui.label(
                RichText::new("Tout est enregistré.")
                    .small()
                    .color(pal.muted),
            );
        }
        files(
            ui,
            state,
            "changes",
            &s.changes,
            &DiffOf::Worktree,
            0.0,
            acts,
        );
    });
    if let Some(label) = s.remote.label() {
        let exchange =
            |ui: &mut egui::Ui, id, verb, commits: usize, list, of, acts: &mut Vec<Act>| {
                if commits == 0 {
                    return;
                }
                let title = format!("{verb} ({commits} commit(s))");
                section(ui, id, title, true, |ui| {
                    files(ui, state, id, list, of, 0.0, acts);
                });
            };
        exchange(
            ui,
            "git-in",
            "↓ À recevoir",
            s.incoming.len(),
            &s.incoming_files,
            &DiffOf::Incoming,
            acts,
        );
        exchange(
            ui,
            "git-out",
            "↑ À envoyer",
            s.outgoing.len(),
            &s.outgoing_files,
            &DiffOf::Outgoing,
            acts,
        );
        if s.remote.tracking.is_none() {
            ui.label(
                RichText::new(format!("{label} n'existe pas encore : un push la créera."))
                    .small()
                    .color(pal.muted),
            );
        } else if s.incoming.is_empty() && s.outgoing.is_empty() {
            ui.label(
                RichText::new(format!("À jour avec {label} (dernier fetch)."))
                    .small()
                    .color(pal.muted),
            );
        }
    }
    section(ui, "git-graph", "Commits".into(), true, |ui| {
        if s.commits.is_empty() {
            ui.label(RichText::new("Aucun commit.").small().color(pal.muted));
        }
        graph(ui, state, s, acts);
    });
    if let Some(name) = &s.remote.name {
        section(ui, "git-remote", format!("Distant : {name}"), false, |ui| {
            let url = s.remote_url.as_deref().unwrap_or("");
            ui.label(RichText::new(url).small().color(pal.muted));
            let idle = !state.git.is_busy();
            if ui
                .add_enabled(idle, egui::Button::new("Détacher").small())
                .on_hover_text("Ne plus utiliser ce dépôt distant, par exemple pour changer son adresse. Aucun commit n'est supprimé.")
                .clicked()
            {
                acts.push(Act::RemoveRemote);
            }
        });
    }
}

/// Window with the differences of the file clicked in the panel.
pub fn diff_window(ctx: &egui::Context, state: &mut AppState) {
    let Some(view) = state.git.sync.diff.clone() else {
        return;
    };
    let pal = Palette::of(ctx);
    let mut open = true;
    let mut edit = false;
    egui::Window::new(&view.file.path)
        .id(egui::Id::unique("git-diff-window"))
        .open(&mut open)
        .collapsible(false)
        .default_pos([340.0, 90.0])
        .default_size([560.0, 420.0])
        .show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new(view.of.label()).small().color(pal.muted));
                edit = ui.small_button("Ouvrir la note").clicked();
            });
            ui.separator();
            match &view.lines {
                None => {
                    ui.label(RichText::new("Chargement…").color(pal.muted));
                }
                Some(Err(e)) => {
                    ui.label(RichText::new(e).color(pal.muted));
                }
                Some(Ok(lines)) if lines.is_empty() => {
                    ui.label(RichText::new("Aucune différence de texte.").color(pal.muted));
                }
                Some(Ok(lines)) => super::git_ui::draw_diff(ui, "git-diff-lines", lines),
            }
        });
    if edit {
        state.git_open_file(&view.file);
    }
    if !open || edit {
        state.git.sync.diff = None;
    }
}

fn kind_color(ui: &egui::Ui, kind: ChangeKind) -> Color32 {
    match kind {
        ChangeKind::Added | ChangeKind::Untracked => green(ui),
        ChangeKind::Modified | ChangeKind::Renamed => warning_color(),
        ChangeKind::Deleted | ChangeKind::Conflict => red(ui),
    }
}

/// `text` cut with an ellipsis to fit in `width`, at the left of `pos`.
fn text_in(ui: &egui::Ui, pos: Pos2, width: f32, text: &str, size: f32, color: Color32) -> f32 {
    let mut job = egui::text::LayoutJob::simple_singleline(
        text.to_string(),
        FontId::proportional(size),
        color,
    );
    job.wrap = egui::text::TextWrapping::truncate_at_width(width.max(0.0));
    let galley = ui.painter().layout_job(job);
    let drawn = galley.size();
    ui.painter()
        .galley(pos - Vec2::new(0.0, drawn.y / 2.0), galley, color);
    drawn.x
}

/// The files as a tree. `of`: the versions their differences compare.
fn files(
    ui: &mut egui::Ui,
    state: &AppState,
    id: &str,
    list: &[FileChange],
    of: &DiffOf,
    indent: f32,
    acts: &mut Vec<Act>,
) {
    let pal = Palette::of(ui.ctx());
    let key = |path: &str| format!("{id}:{path}");
    let collapsed = &state.git.sync.collapsed;
    for row in file_tree(list, |p| collapsed.contains(&key(p))) {
        let (rect, resp) =
            ui.allocate_exact_size(Vec2::new(ui.available_width(), FILE_ROW), Sense::click());
        if !ui.is_rect_visible(rect) {
            continue;
        }
        let hover = Rect::from_min_max(rect.min + Vec2::new(indent, 0.0), rect.max);
        if resp.hovered() {
            ui.painter()
                .rect_filled(hover, 4.0, pal.border.gamma_multiply(0.6));
        }
        let at = |depth: usize| hover.left_center() + Vec2::new(6.0 + 12.0 * depth as f32, 0.0);
        let right = rect.right_center() - Vec2::new(8.0, 0.0);
        let badge = |text: &str, color| {
            ui.painter().text(
                right,
                Align2::RIGHT_CENTER,
                text,
                FontId::proportional(11.5),
                color,
            );
        };
        match row {
            TreeRow::Dir {
                depth,
                name,
                path,
                files,
            } => {
                let folded = collapsed.contains(&key(&path));
                let caret = if folded {
                    icons::CARET_RIGHT
                } else {
                    icons::CARET_DOWN
                };
                let p = at(depth);
                ui.painter()
                    .text(p, Align2::LEFT_CENTER, caret, icons::font(10.0), pal.muted);
                let p = p + Vec2::new(14.0, 0.0);
                text_in(ui, p, right.x - 24.0 - p.x, &name, 13.0, pal.muted);
                badge(&files.to_string(), pal.faint);
                if resp.clicked() {
                    acts.push(Act::ToggleDir(key(&path)));
                }
            }
            TreeRow::File { depth, name, index } => {
                let f = &list[index];
                let p = at(depth) + Vec2::new(14.0, 0.0);
                let color = if f.in_vault { pal.text } else { pal.faint };
                text_in(ui, p, right.x - 20.0 - p.x, &name, 13.0, color);
                badge(f.kind.letter(), kind_color(ui, f.kind));
                let diff = || Act::Diff(f.clone(), of.clone());
                if resp.clicked() {
                    acts.push(diff());
                }
                resp.context_menu(|ui| {
                    if ui.button("Ouvrir").clicked() {
                        acts.push(Act::Open(f.clone()));
                        ui.close();
                    }
                    if ui.button("Voir les différences").clicked() {
                        acts.push(diff());
                        ui.close();
                    }
                });
                resp.on_hover_text(format!("{} ({})", f.path, f.kind.label()));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Commit graph
// ---------------------------------------------------------------------------

fn lane_color(dark: bool, lane: usize) -> Color32 {
    const DARK: [(u8, u8, u8); 6] = [
        (0x9b, 0x8c, 0xff),
        (0x4f, 0xb8, 0xe8),
        (0xe8, 0xa0, 0x3c),
        (0x5c, 0xc9, 0x8a),
        (0xee, 0x7f, 0xb0),
        (0xb8, 0xc0, 0x50),
    ];
    const LIGHT: [(u8, u8, u8); 6] = [
        (0x70, 0x5d, 0xcf),
        (0x1b, 0x7f, 0xb5),
        (0xb8, 0x6a, 0x00),
        (0x1e, 0x8a, 0x4c),
        (0xc2, 0x3b, 0x7a),
        (0x75, 0x7d, 0x10),
    ];
    let (r, g, b) = if dark { DARK } else { LIGHT }[lane % 6];
    Color32::from_rgb(r, g, b)
}

/// Horizontal position of a lane, from the left of the row.
fn lane_x(lane: usize) -> f32 {
    8.0 + LANE * lane.min(MAX_LANES - 1) as f32
}

fn graph(ui: &mut egui::Ui, state: &AppState, s: &Snapshot, acts: &mut Vec<Act>) {
    let pal = Palette::of(ui.ctx());
    let now = unix_now();
    let lanes = s
        .rows
        .iter()
        .flat_map(|r| r.below.iter().map(|e| e.1).chain([r.lane]))
        .max()
        .unwrap_or(0);
    let left = lane_x(lanes) + 10.0;
    // The lines of consecutive rows must touch.
    ui.spacing_mut().item_spacing.y = 0.0;
    for (i, (c, row)) in s.commits.iter().zip(&s.rows).enumerate() {
        let (rect, resp) =
            ui.allocate_exact_size(Vec2::new(ui.available_width(), COMMIT_ROW), Sense::click());
        let open = state.git.sync.selected.as_ref() == Some(&c.sha);
        if ui.is_rect_visible(rect) {
            let body = Rect::from_min_max(rect.min + Vec2::new(left - 4.0, 0.0), rect.max);
            if open {
                ui.painter().rect_filled(body, 4.0, pal.accent_soft);
            } else if resp.hovered() {
                ui.painter()
                    .rect_filled(body, 4.0, pal.border.gamma_multiply(0.6));
            }
            let exchange = if s.incoming.contains(&c.sha) {
                Some(ARROW_DOWN)
            } else if s.outgoing.contains(&c.sha) {
                Some(ARROW_UP)
            } else {
                None
            };
            draw_lanes(ui, rect, row, exchange.is_some());
            draw_commit(ui, rect, left, c, exchange, now);
        }
        if resp.clicked() {
            acts.push(Act::ToggleCommit(i));
        }
        let place = if s.incoming.contains(&c.sha) {
            "\nSur le distant seulement : arrivera avec un pull"
        } else if s.outgoing.contains(&c.sha) {
            "\nLocal seulement : partira avec un push"
        } else {
            ""
        };
        resp.on_hover_ui(|ui| {
            ui.label(format!(
                "{}\n{} · {}\n{}{place}",
                c.subject,
                c.author,
                format_timestamp(c.time),
                c.sha
            ));
        });
        if !open {
            continue;
        }
        let top = ui.cursor().top();
        match state.git.sync.files.get(&c.sha) {
            Some(Some(list)) if list.is_empty() => {
                note(ui, left, "Aucun fichier modifié.");
            }
            Some(Some(list)) => {
                let of = DiffOf::Commit {
                    sha: c.sha.clone(),
                    parent: c.parents.first().cloned(),
                };
                files(ui, state, &c.sha, list, &of, left, acts);
            }
            _ => note(ui, left, "Chargement…"),
        }
        // The lanes go on beside the files.
        let bottom = ui.cursor().top();
        for &(_, to) in &row.below {
            let x = rect.left() + lane_x(to);
            ui.painter().line_segment(
                [Pos2::new(x, top), Pos2::new(x, bottom)],
                Stroke::new(1.6, lane_color(ui.visuals().dark_mode, to)),
            );
        }
    }
    if s.commits.len() >= crate::git_sync::MAX_COMMITS {
        note(ui, left, "Commits plus anciens non affichés.");
    }
}

fn note(ui: &mut egui::Ui, indent: f32, text: &str) {
    let (rect, _) =
        ui.allocate_exact_size(Vec2::new(ui.available_width(), FILE_ROW), Sense::hover());
    let color = Palette::of(ui.ctx()).muted;
    let pos = rect.left_center() + Vec2::new(indent + 6.0, 0.0);
    text_in(ui, pos, rect.right() - pos.x, text, 12.0, color);
}

fn draw_lanes(ui: &egui::Ui, rect: Rect, row: &GraphRow, hollow: bool) {
    let dark = ui.visuals().dark_mode;
    let painter = ui.painter();
    let x = |lane| rect.left() + lane_x(lane);
    let mid = rect.center().y;
    let edge = |from: Pos2, to: Pos2, color| {
        let stroke = Stroke::new(1.6, color);
        if from.x == to.x {
            painter.line_segment([from, to], stroke);
        } else {
            let half = (from.y + to.y) / 2.0;
            painter.add(egui::epaint::CubicBezierShape::from_points_stroke(
                [from, Pos2::new(from.x, half), Pos2::new(to.x, half), to],
                false,
                Color32::TRANSPARENT,
                stroke,
            ));
        }
    };
    for &(from, to) in &row.above {
        edge(
            Pos2::new(x(from), rect.top()),
            Pos2::new(x(to), mid),
            lane_color(dark, from),
        );
    }
    for &(from, to) in &row.below {
        edge(
            Pos2::new(x(from), mid),
            Pos2::new(x(to), rect.bottom()),
            lane_color(dark, to),
        );
    }
    let dot = Pos2::new(x(row.lane), mid);
    let color = lane_color(dark, row.lane);
    if hollow {
        // Not on both sides yet.
        painter.circle(dot, 4.0, ui.visuals().panel_fill, Stroke::new(1.8, color));
    } else {
        painter.circle_filled(dot, 4.0, color);
    }
}

fn draw_commit(
    ui: &egui::Ui,
    rect: Rect,
    left: f32,
    c: &GraphCommit,
    exchange: Option<&str>,
    now: i64,
) {
    let pal = Palette::of(ui.ctx());
    let mut right = rect.right() - 6.0;
    if let Some(icon) = exchange {
        ui.painter().text(
            Pos2::new(right, rect.center().y),
            Align2::RIGHT_CENTER,
            icon,
            icons::font(13.0),
            pal.accent,
        );
        right -= 18.0;
    }
    let mut x = rect.left() + left;
    let line = rect.top() + 11.0;
    for (kind, name) in &c.refs {
        let (fill, color) = match kind {
            RefKind::Head => (pal.accent, Color32::WHITE),
            RefKind::Branch => (pal.accent_soft, pal.accent),
            RefKind::Remote => (pal.border, pal.muted),
            RefKind::Tag => (warning_color().gamma_multiply(0.2), warning_color()),
        };
        // Labels never take the whole line.
        let room = (right - x) * 0.45;
        if room < 24.0 {
            break;
        }
        let background = ui.painter().add(egui::Shape::Noop);
        let w = text_in(ui, Pos2::new(x + 4.0, line), room, name, 10.5, color);
        let chip = Rect::from_min_size(Pos2::new(x, line - 7.5), Vec2::new(w + 8.0, 15.0));
        ui.painter()
            .set(background, egui::Shape::rect_filled(chip, 4.0, fill));
        x = chip.right() + 4.0;
    }
    text_in(
        ui,
        Pos2::new(x, line),
        right - x,
        &c.subject,
        13.0,
        pal.text,
    );
    let x = rect.left() + left;
    text_in(
        ui,
        Pos2::new(x, rect.top() + 27.0),
        right - x,
        &format!(
            "{} · {} · {}",
            relative_time(now, c.time),
            c.short(),
            c.author
        ),
        11.0,
        pal.muted,
    );
}
