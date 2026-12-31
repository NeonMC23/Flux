//! Terminal rendering and view composition.

use std::io::Write;

use crossterm::cursor::MoveTo;
use crossterm::queue;
use crossterm::style::{Attribute, Color, Print, SetAttribute, SetForegroundColor};
use crossterm::terminal::{Clear, ClearType};
use flux_app::ImportStage;

use crate::*;

impl Tui {
    pub(crate) fn draw(&mut self, out: &mut impl Write) -> std::io::Result<()> {
        let (raw_width, raw_height) = terminal::size().unwrap_or((80, 24));
        self.draw_sized(out, raw_width, raw_height)
    }

    /// Renders for an explicit terminal size. Kept separate from [`draw`] so
    /// layout behavior can be regression-tested at fixed dimensions.
    pub(crate) fn draw_sized(
        &mut self,
        out: &mut impl Write,
        raw_width: u16,
        raw_height: u16,
    ) -> std::io::Result<()> {
        if terminal_too_small(raw_width, raw_height) {
            queue!(out, MoveTo(0, 0), Clear(ClearType::All))?;
            if raw_width > 0 {
                self.line(
                    out,
                    0,
                    "Terminal too small — resize to at least 20x6.",
                    usize::from(raw_width),
                    true,
                )?;
            }
            if raw_height > 1 && raw_width > 0 {
                self.line(
                    out,
                    raw_height - 1,
                    "q/Ctrl-C quit",
                    usize::from(raw_width),
                    false,
                )?;
            }
            out.flush()?;
            return Ok(());
        }
        let (width, height) = clamp_terminal_size(raw_width, raw_height);
        // A fresh pty can report 0 columns; lay out for at least a
        // minimal sane width rather than dividing the void.
        queue!(out, MoveTo(0, 0), Clear(ClearType::All))?;
        let sidebar = self.sidebar_width(width, height);
        self.content_offset = if sidebar > 0 { sidebar + 2 } else { 0 };
        let content_width = width.saturating_sub(self.content_offset);

        if !detail_view_fits(height)
            && matches!(
                self.mode,
                Mode::InfoView
                    | Mode::QueueView
                    | Mode::LyricsView
                    | Mode::ImportScanning
                    | Mode::ImportReview
                    | Mode::ImportPreparing
                    | Mode::ImportPublishing
            )
        {
            self.line(
                out,
                0,
                "Terminal too small for this view — resize to at least 8 rows or press Esc.",
                width,
                true,
            )?;
            self.line(out, (height - 1) as u16, "Esc back · q quit", width, false)?;
            out.flush()?;
            return Ok(());
        }

        // Header, navigation tabs, playback summary and contextual title.
        let library_label = self.library_header_identity(width);
        let mode_label = match self.mode {
            Mode::QueueView => "queue",
            Mode::InfoView => "help",
            Mode::LyricsView => "lyrics",
            Mode::ImportScanning
            | Mode::ImportReview
            | Mode::ImportPreparing
            | Mode::ImportPublishing => "import",
            Mode::FormInput => "edit",
            Mode::CommandInput => "command",
            Mode::TrackMovePick => "move",
            Mode::ArtistDeletion => "delete",
            Mode::ImportAlbumPick => "import",
            Mode::ImportParticipants | Mode::ImportParticipantPick => "participants",
            Mode::AlbumParticipants | Mode::AlbumParticipantPick => "participants",
            Mode::ConfirmAlbumParticipantRemove => "confirm",
            Mode::AlbumTransferPick | Mode::AlbumTransferReview => "transfer",
            Mode::ArtistOwnerPick | Mode::ArtistAlbumPick => "transfer",
            Mode::ConfirmTrackMove
            | Mode::ConfirmTrackReplacement
            | Mode::ConfirmTrackDelete
            | Mode::ConfirmAlbumDelete
            | Mode::ConfirmArtistDelete
            | Mode::ConfirmPlaylist
            | Mode::ConfirmQueueClear => "confirm",
            Mode::Normal => self.view.label(),
            _ => "input",
        };
        let mut header = if width < 60 {
            format!("Flux · {mode_label}")
        } else {
            format!("Flux · {library_label} · {mode_label}")
        };
        if self.controller.queue_len() > 0 {
            header.push_str(&format!(" · queue {}", self.controller.queue_len()));
        }
        let repeat = self.controller.playback_mode().label();
        if width >= 72 && repeat != "normal" {
            header.push_str(&format!(" · {repeat}"));
        }
        if !self.search.trim().is_empty() {
            header.push_str(&format!(" · “{}”", truncate_to_width(&self.search, 20)));
        }
        if self.controller.portable_recovery().is_some() {
            header.push_str(" · recovered");
        }
        if self.controller.legacy_index_write_protected() {
            header.push_str(" · index protected");
        }
        if self.controller.is_scanning() {
            header.push_str(" · scanning…");
        }
        self.line_absolute(out, 0, &header, width, true)?;

        let compact_layout = width < 70 || height < 16 || self.layout == LayoutMode::Compact;
        if sidebar > 0 {
            self.draw_sidebar(out, 1, height.saturating_sub(4), sidebar, content_width)?;
        } else if !compact_layout {
            self.draw_tabs(out, 1, width)?;
        }
        let context_y = if sidebar > 0 {
            self.draw_now_playing_summary(out, 1, content_width)?;
            2
        } else {
            let playing_y = if compact_layout { 1 } else { 2 };
            let mut playing = self.now_playing_line(width);
            if compact_layout {
                playing = truncate_to_width(&playing, width);
            }
            self.line(out, playing_y, &playing, content_width, false)?;
            if compact_layout { 2 } else { 3 }
        };
        let list_top = (context_y + 1) as usize;
        let detail_height = height.saturating_sub(list_top + 3).max(1);
        let context = match self.mode {
            Mode::InfoView => self.info_title.clone(),
            Mode::QueueView => "Queue · stable entry order".to_owned(),
            Mode::LyricsView => self.lyrics_title.clone(),
            Mode::ImportScanning
            | Mode::ImportReview
            | Mode::ImportPreparing
            | Mode::ImportPublishing => {
                "Import · Source → Destination → Verify → Import".to_owned()
            }
            Mode::FormInput => self
                .form
                .as_ref()
                .map(|form| form.title.clone())
                .unwrap_or_else(|| "Edit".to_owned()),
            Mode::CommandInput => "Command palette".to_owned(),
            Mode::TrackMovePick => "Move track · choose an album or standalone".to_owned(),
            Mode::TrackReplacementInput => "Replace or repair managed audio".to_owned(),
            Mode::ConfirmTrackMove => "Confirm track move".to_owned(),
            Mode::ConfirmTrackReplacement => "Confirm audio replacement".to_owned(),
            Mode::ConfirmTrackDelete => "Confirm track deletion".to_owned(),
            Mode::ConfirmAlbumDelete => "Confirm empty-album deletion".to_owned(),
            Mode::ImportAlbumPick => "Import into an existing album · choose a target".to_owned(),
            Mode::ImportParticipants => self
                .import_review_candidate_title()
                .map(|title| format!("Import Album participants · {title}"))
                .unwrap_or_else(|| "Import Album participants".to_owned()),
            Mode::ImportParticipantPick => {
                "Add import Album participant · choose an Artist".to_owned()
            }
            Mode::AlbumParticipants => self
                .detail
                .and_then(|detail| match detail {
                    Detail::Album(id) => self.controller.album(id),
                    _ => None,
                })
                .map(|album| format!("Album participants · {}", album.title))
                .unwrap_or_else(|| "Album participants".to_owned()),
            Mode::AlbumParticipantPick => "Add Album participant · choose an Artist".to_owned(),
            Mode::ConfirmAlbumParticipantRemove => "Confirm Album participation removal".to_owned(),
            Mode::AlbumTransferPick => "Transfer album · choose a destination artist".to_owned(),
            Mode::AlbumTransferReview => self
                .album_transfer
                .as_ref()
                .map(|plan| {
                    format!(
                        "Transfer album · {} → {} · {} track(s) · {} issue(s)",
                        artist_display_name(&self.controller, plan.from_owner),
                        artist_display_name(&self.controller, plan.to_owner),
                        plan.tracks.len(),
                        plan.issues.len()
                    )
                })
                .unwrap_or_else(|| "Album transfer".to_owned()),
            Mode::ArtistOwnerPick => "Transfer track · choose a surviving owner".to_owned(),
            Mode::ArtistAlbumPick => "Transfer track · choose an album or create one".to_owned(),
            Mode::ArtistDeletion => self
                .artist_deletion
                .as_ref()
                .map(|plan| {
                    format!(
                        "Delete artist · {} · {} owned · {} credited · {} issue(s)",
                        plan.artist_name,
                        plan.owned_tracks.len(),
                        plan.credited_tracks.len(),
                        plan.issues.len()
                    )
                })
                .unwrap_or_else(|| "Delete artist".to_owned()),
            Mode::ConfirmArtistDelete => "Confirm artist deletion".to_owned(),
            Mode::LyricsExportInput => "Export managed lyrics".to_owned(),
            Mode::ImportAssetInput => "Attach import asset".to_owned(),
            _ => self.view_title(),
        };
        queue!(out, SetForegroundColor(self.accent()))?;
        self.line(out, context_y, &context, content_width, true)?;
        queue!(out, SetForegroundColor(Color::Reset))?;

        if self.mode == Mode::InfoView {
            let max_scroll = self.info_lines.len().saturating_sub(detail_height);
            self.info_scroll = self.info_scroll.min(max_scroll);
            for (row, line) in self
                .info_lines
                .iter()
                .skip(self.info_scroll)
                .take(detail_height)
                .enumerate()
            {
                self.line(out, (list_top + row) as u16, line, content_width, false)?;
            }
        } else if self.mode == Mode::QueueView {
            self.draw_queue_view(out, list_top, detail_height, content_width)?;
        } else if self.mode == Mode::LyricsView {
            self.update_lyrics_follow();
            let max_scroll = self.lyrics_lines.len().saturating_sub(detail_height);
            self.lyrics_scroll = self.lyrics_scroll.min(max_scroll);
            for (row, line) in self
                .lyrics_lines
                .iter()
                .skip(self.lyrics_scroll)
                .take(detail_height)
                .enumerate()
            {
                self.line(out, (list_top + row) as u16, line, width, false)?;
            }
        } else if matches!(
            self.mode,
            Mode::ImportScanning | Mode::ImportReview | Mode::ImportPreparing
        ) {
            self.draw_import_view(out, list_top, detail_height, content_width)?;
        } else if self.mode == Mode::ImportAlbumPick {
            self.draw_import_album_picker(out, list_top, detail_height, content_width)?;
        } else if self.mode == Mode::ImportParticipants {
            self.draw_import_participants(out, list_top, detail_height, content_width)?;
        } else if self.mode == Mode::ImportParticipantPick {
            self.draw_import_participant_picker(out, list_top, detail_height, content_width)?;
        } else if matches!(
            self.mode,
            Mode::AlbumParticipants | Mode::ConfirmAlbumParticipantRemove
        ) {
            self.draw_album_participants(out, list_top, detail_height, content_width)?;
        } else if self.mode == Mode::AlbumParticipantPick {
            self.draw_album_participant_picker(out, list_top, detail_height, content_width)?;
        } else if self.mode == Mode::AlbumTransferPick {
            self.draw_album_transfer_picker(out, list_top, detail_height, content_width)?;
        } else if self.mode == Mode::AlbumTransferReview {
            self.draw_album_transfer_review(out, list_top, detail_height, content_width)?;
        } else if self.mode == Mode::ArtistOwnerPick {
            self.draw_artist_owner_picker(out, list_top, detail_height, content_width)?;
        } else if self.mode == Mode::ArtistAlbumPick {
            self.draw_artist_album_picker(out, list_top, detail_height, content_width)?;
        } else if self.mode == Mode::ArtistDeletion {
            self.draw_artist_deletion(out, list_top, detail_height, content_width)?;
        } else if self.mode == Mode::TrackMovePick {
            self.draw_move_picker(out, list_top, detail_height, content_width)?;
        } else if self.mode == Mode::FormInput {
            self.draw_form(out, list_top, detail_height, content_width)?;
        } else {
            self.draw_workspace(out, list_top, detail_height, content_width)?;
        }

        // One primary playback timeline, shared by every layout.
        self.draw_timeline(out, (height - 3) as u16, content_width)?;

        // Status / error line.
        let status_y = (height - 2) as u16;
        if let Some(error) = &self.audio_error {
            queue!(out, SetForegroundColor(Color::Red))?;
            self.line_absolute(out, status_y, error, width, false)?;
            queue!(out, SetForegroundColor(Color::Reset))?;
        } else if let Some(error) = self.controller.last_error() {
            queue!(out, SetForegroundColor(Color::Red))?;
            self.line_absolute(out, status_y, error, width, false)?;
            queue!(out, SetForegroundColor(Color::Reset))?;
        } else if let Some(message) = &self.lifecycle_msg {
            self.line_absolute(out, status_y, message, width, false)?;
        } else if let Some(status) = self.controller.last_status() {
            self.line_absolute(out, status_y, status, width, false)?;
        }

        // Help / input line.
        let input_line = |prefix: &str| fit_input_line(prefix, &self.input, width);
        let help = match self.mode {
            Mode::Normal if width < 60 => {
                "↑/↓ select · Enter open · Esc back · ? help · q quit".to_owned()
            }
            Mode::Normal if width < 100 => {
                "↑/↓ select · Enter open/play · Esc back · / search · ? help · q quit"
                    .to_owned()
            }
            Mode::Normal => self.help_line(),
            Mode::InfoView => format!(
                "Help/details — ↑/↓ scroll · PgUp/PgDn · Esc/Q back · {}-{} of {}",
                self.info_scroll + 1,
                (self.info_scroll + detail_height).min(self.info_lines.len()),
                self.info_lines.len()
            ),
            Mode::QueueView => {
                "Queue — ↑/↓ select · Enter play · Del/d remove · Ctrl+↑/↓ reorder · Esc/Q back"
                    .to_owned()
            }
            Mode::ScanInput => input_line("Scan folder (Enter scan, Esc cancel): "),
            Mode::SearchInput => input_line("Search (Enter apply, Esc cancel): "),
            Mode::FormInput => {
                "Form — Tab/↑/↓ field · type to edit · Enter save · Esc cancel".to_owned()
            }
            Mode::CommandInput => input_line("Command (:tracks :artists :albums :queue :viz :layout <name>): "),
            Mode::ConfirmPlaylist => {
                "Playlist change — y confirms · any other key cancels".to_owned()
            }
            Mode::ConfirmQueueClear => {
                "Clear pending queue entries — active playback is preserved · y confirms".to_owned()
            }
            Mode::AlbumParticipants => {
                "Album participants — ↑/↓ select · Enter opens Artist · a adds · r removes · Esc back".to_owned()
            }
            Mode::AlbumParticipantPick => {
                "Add participant — ↑/↓ choose Artist · Enter adds · Esc back".to_owned()
            }
            Mode::ConfirmAlbumParticipantRemove => {
                "Remove participation — y confirms · any other key cancels".to_owned()
            }
            Mode::ImportAlbumPick => {
                "Fixed target — ↑/↓ choose album · Enter apply to every candidate · Esc cancel".to_owned()
            }
            Mode::ImportParticipants => {
                "Import participants — ↑/↓ select · a adds · r removes · Esc back".to_owned()
            }
            Mode::ImportParticipantPick => {
                "Add import participant — ↑/↓ choose Artist · Enter adds · Esc back".to_owned()
            }
            Mode::AlbumTransferPick => {
                "Album transfer — ↑/↓ choose destination artist · Enter review · Esc cancel".to_owned()
            }
            Mode::AlbumTransferReview => {
                "Album transfer — ↑/↓ track · c toggle destination credit · y execute when ready · Esc cancel".to_owned()
            }
            Mode::ArtistOwnerPick => {
                "Track transfer — ↑/↓ choose surviving owner · Enter next · Esc cancel".to_owned()
            }
            Mode::ArtistAlbumPick => {
                "Track transfer — ↑/↓ choose album or New album · Enter apply · Esc back".to_owned()
            }
            Mode::ArtistDeletion => {
                "Artist deletion — ↑/↓ track · t transfer · r remove credit · d delete twice · u reset · a auto · b owned albums · y publish · Esc cancel".to_owned()
            }
            Mode::TrackMovePick => {
                "Move — ↑/↓ choose · Enter review · s standalone · Esc cancel".to_owned()
            }
            Mode::TrackReplacementInput => input_line("Replacement audio path (Enter review, Esc cancel): "),
            Mode::ConfirmTrackMove
            | Mode::ConfirmTrackReplacement
            | Mode::ConfirmTrackDelete
            | Mode::ConfirmAlbumDelete
            | Mode::ConfirmArtistDelete => {
                "Review the status line — y confirms · any other key cancels".to_owned()
            }
            Mode::LyricsExportInput => input_line("Export lyrics path (Enter write, Esc cancel): "),
            Mode::ImportAssetInput => input_line("Asset path (Enter apply, - clears, Esc cancel): "),
            Mode::ImportInput => {
                input_line("Copy import paths separated by ; (Enter import, Esc cancel): ")
            }
            Mode::TrackEditInput => input_line(
                "Edit track title|album|track|disc|artist-id|credit-ids (Enter save, Esc cancel): ",
            ),
            Mode::ArtistCreateInput => input_line("New artist name (Enter create, Esc cancel): "),
            Mode::ArtistRenameInput => {
                input_line("Edit artist-id|name|aliases;aliases|description|image-path (empty image preserves, - removes; Enter save, Esc cancel): ")
            }
            Mode::AlbumEditInput => input_line(
                "Edit album-id|title|release-type|cover-path (empty cover preserves, - removes; Enter save, Esc cancel): ",
            ),
            Mode::TrackArtworkInput => input_line(
                "Track artwork: track-id|image-path or track-id|- (Enter save, Esc cancel): ",
            ),
            Mode::TrackLyricsInput => input_line(
                "Managed lyrics: track-id|UTF-8-file or track-id|- (Enter save, Esc cancel): ",
            ),
            Mode::OpenInput => {
                input_line("Open canonical library folder (Enter switch, Esc cancel): ")
            }
            Mode::CreateInput => {
                input_line("Create canonical library folder (Enter create+switch, Esc cancel): ")
            }
            Mode::MigrateSourceInput => {
                input_line("Legacy index file to migrate (Enter next, Esc cancel): ")
            }
            Mode::MigrateDestInput => {
                input_line("Migration destination folder (Enter plan, Esc cancel): ")
            }
            Mode::MigrateConfirm => {
                "Migration planned — review the status line: y executes, Esc cancels.".to_owned()
            }
            Mode::MigratedDone => {
                "Migration done — a opens the migrated library, Esc keeps the current one."
                    .to_owned()
            }
            Mode::LyricsView => {
                "Lyrics — ↑/↓ scroll · f follow · x export · Esc back · q quits.".to_owned()
            }
            Mode::ImportScanning | Mode::ImportPreparing => {
                "Import worker running — Esc cancels · q quits after the worker stops.".to_owned()
            }
            Mode::ImportPublishing => {
                "Publishing in background — Esc requests cancellation before the final commit · navigation and playback stay available · q quits."
                    .to_owned()
            }
            Mode::ImportReview if width < 80 => {
                "Review — ↑/↓ · Space toggle · u update · Enter import · Esc cancel"
                    .to_owned()
            }
            Mode::ImportReview => {
                "Review — ↑/↓ · Space toggle · u update exact · p participants · e edit · F album · A/T/L assets · Enter import · Esc cancel"
                    .to_owned()
            }
            Mode::ConfirmPreserveIndex => {
                "Preserve and replace protected index? y confirms; any other key cancels."
                    .to_owned()
            }
            Mode::ConfirmAcknowledgeRecovery => {
                "Acknowledge portable recovery? y confirms; any other key cancels.".to_owned()
            }
        };
        self.line_absolute(out, (height - 1) as u16, &help, width, false)?;

        out.flush()
    }

    pub(crate) fn draw_tabs(
        &self,
        out: &mut impl Write,
        y: u16,
        width: usize,
    ) -> std::io::Result<()> {
        queue!(out, MoveTo(0, y), Clear(ClearType::UntilNewLine))?;
        if width < 70 {
            let label = format!("{} · Tab switches views · ? help", self.view.label());
            self.line_at(out, 0, y, &label, width, true)?;
            return Ok(());
        }
        let mut x = 0usize;
        for view in View::ALL {
            let active = view == self.view;
            let label = format!(" {} ", view.label());
            if active {
                queue!(
                    out,
                    SetForegroundColor(Color::Rgb {
                        r: 0xff,
                        g: 0x66,
                        b: 0xcc,
                    }),
                    SetAttribute(Attribute::Reverse)
                )?;
            } else {
                queue!(out, SetForegroundColor(Color::Grey))?;
            }
            queue!(out, Print(&label))?;
            if active {
                queue!(out, SetAttribute(Attribute::Reset))?;
            }
            x += display_width(&label);
            if x >= width {
                break;
            }
        }
        queue!(out, SetForegroundColor(Color::Reset))?;
        Ok(())
    }

    pub(crate) fn draw_visualizer(
        &mut self,
        out: &mut impl Write,
        x: usize,
        y: u16,
        width: usize,
        height: usize,
    ) -> std::io::Result<()> {
        if width < 4 || height == 0 {
            return Ok(());
        }
        if self.controller.player_state() == PlaybackState::Playing
            && self.controller.audio_status().is_ready()
            && !self.controller.reduced_motion()
        {
            let waveform = self.controller.waveform();
            self.scope.update(&waveform);
        } else {
            self.scope.reset();
        }
        let canvas = visualization_canvas(
            self.scope.samples(),
            self.viz_mode,
            self.viz_gain,
            width,
            height,
        );
        let accent = self.accent();
        for (row, line) in canvas.into_iter().enumerate() {
            queue!(
                out,
                MoveTo((self.content_offset + x) as u16, y + row as u16),
                SetForegroundColor(accent),
                Print(truncate_to_width(&line, width)),
                SetForegroundColor(Color::Reset)
            )?;
        }
        Ok(())
    }

    pub(crate) fn draw_workspace(
        &mut self,
        out: &mut impl Write,
        top: usize,
        height: usize,
        width: usize,
    ) -> std::io::Result<()> {
        if self.layout == LayoutMode::Visualizer {
            return self.draw_visualizer(out, 0, top as u16, width, height);
        }
        if self.layout == LayoutMode::Player {
            return self.draw_player_page(out, top, height, width);
        }
        let side = self.side_panel_width(width, height);
        let list_width = width.saturating_sub(side + usize::from(side > 0));
        self.draw_list(out, top, height, list_width)?;
        if side > 0 {
            queue!(out, SetForegroundColor(Color::DarkGrey))?;
            for row in top..(top + height) {
                queue!(
                    out,
                    MoveTo((self.content_offset + list_width) as u16, row as u16),
                    Print("│")
                )?;
            }
            queue!(out, SetForegroundColor(Color::Reset))?;
            self.draw_side_panel(out, top, height, width - side, side)?;
        }
        Ok(())
    }

    pub(crate) fn side_panel_width(&self, width: usize, height: usize) -> usize {
        if self.layout == LayoutMode::Standard && width >= 86 && height >= 10 {
            (width / 3).clamp(22, 38)
        } else {
            0
        }
    }

    pub(crate) fn draw_list(
        &mut self,
        out: &mut impl Write,
        top: usize,
        height: usize,
        width: usize,
    ) -> std::io::Result<()> {
        let rows = self.view_rows();
        let len = rows.len();
        self.cursor = self.cursor.min(len.saturating_sub(1));
        if self.cursor < self.offset {
            self.offset = self.cursor;
        }
        if self.cursor >= self.offset + height {
            self.offset = self.cursor + 1 - height;
        }
        self.offset = self.offset.min(len.saturating_sub(height));
        if rows.is_empty() {
            if self.view == View::Tracks
                && self.detail.is_none()
                && self.active_collection.is_none()
            {
                let message = self.empty_rows_message();
                self.line(out, top as u16, &message, width, false)?;
                return Ok(());
            }
            let message = if let Some(detail) = self.detail {
                match detail {
                    Detail::Artist(_) => "This artist has no tracks or albums in the library.",
                    Detail::Album(_) if self.search.trim().is_empty() => {
                        "This album has no tracks."
                    }
                    Detail::Album(_) => "No tracks in this album match the search.",
                    Detail::Playlist(_) if self.search.trim().is_empty() => {
                        "This playlist is empty. Add tracks with :playlist <name>."
                    }
                    Detail::Playlist(_) => "No tracks in this playlist match the search.",
                }
            } else {
                match self.view {
                    View::Home => {
                        "Library overview. Enter opens a collection; import music to fill it."
                    }
                    View::Tracks if self.active_collection.is_some() => {
                        "No tracks in this collection match the current search."
                    }
                    View::Tracks => {
                        "Library is empty — press o to scan a folder, i to import files, or ? for help."
                    }
                    View::Artists => "No artists yet. Import music or press P to create one.",
                    View::Albums if self.favorites_only => "No albums match the current search.",
                    View::Albums => "No albums yet. Import music or create one in Library setup.",
                    View::Playlists => "No playlists yet — press N to create one.",
                    View::Collections => "No collections match the search.",
                    View::Lyrics => {
                        "No managed lyrics yet. Open a track and press S to attach lyrics."
                    }
                    View::Settings => "No settings available.",
                }
            };
            self.line(out, top as u16, message, width, false)?;
            return Ok(());
        }
        for (row, item) in rows.iter().skip(self.offset).take(height).enumerate() {
            let index = self.offset + row;
            let text = format!(
                "{} {}",
                if index == self.cursor { ">" } else { " " },
                self.row_text(*item, width.saturating_sub(2))
            );
            let text = truncate_to_width(&text, width);
            let y = (top + row) as u16;
            if index == self.cursor {
                queue!(
                    out,
                    MoveTo(self.content_offset as u16, y),
                    SetAttribute(Attribute::Reverse)
                )?;
                self.line(out, y, &text, width, false)?;
                queue!(out, SetAttribute(Attribute::Reset))?;
            } else {
                self.line(out, y, &text, width, false)?;
            }
        }
        Ok(())
    }

    pub(crate) fn draw_side_panel(
        &mut self,
        out: &mut impl Write,
        top: usize,
        height: usize,
        x: usize,
        width: usize,
    ) -> std::io::Result<()> {
        if width < 8 {
            return Ok(());
        }
        let current = self.controller.current_track();
        let mut y = top;
        queue!(out, SetForegroundColor(self.accent()))?;
        self.line_at(out, x, y as u16, "NOW PLAYING", width, true)?;
        queue!(out, SetForegroundColor(Color::Reset))?;
        y += 1;
        if let Some(track) = current {
            self.line_at(out, x, y as u16, &display_title(track), width, true)?;
            y += 1;
            self.line_at(
                out,
                x,
                y as u16,
                &format!(
                    "{} · {}",
                    self.controller
                        .current_id()
                        .map(|id| credit_display(&self.controller, id))
                        .unwrap_or_default(),
                    display_album(track)
                ),
                width,
                false,
            )?;
            y += 1;
        } else {
            self.line_at(out, x, y as u16, "Nothing playing", width, false)?;
            y += 1;
            self.line_at(
                out,
                x,
                y as u16,
                "Select a track and press Enter.",
                width,
                false,
            )?;
            y += 1;
        }
        if self.viz_visible && y + 3 < top + height {
            queue!(out, SetForegroundColor(self.accent()))?;
            self.line_at(
                out,
                x,
                y as u16,
                &format!("VISUALIZER · {}", self.viz_mode.label()),
                width,
                true,
            )?;
            queue!(out, SetForegroundColor(Color::Reset))?;
            y += 1;
            let viz_height = (top + height).saturating_sub(y + 2).clamp(2, 10);
            self.draw_visualizer(out, x, y as u16, width, viz_height)?;
            y += viz_height;
        }
        let entries = self.controller.queue_entries();
        let current_index = self
            .controller
            .current_queue_entry_id()
            .and_then(|entry| self.controller.queue_entry_index(entry))
            .map_or(0, |index| index + 1);
        let up_next = entries
            .iter()
            .skip(current_index)
            .take((top + height).saturating_sub(y + 1))
            .collect::<Vec<_>>();
        if !up_next.is_empty() {
            queue!(out, SetForegroundColor(self.accent()))?;
            self.line_at(out, x, y as u16, "UP NEXT", width, true)?;
            queue!(out, SetForegroundColor(Color::Reset))?;
            y += 1;
            for entry in up_next {
                let label = self.controller.track(entry.track()).map_or_else(
                    || "Missing track".to_owned(),
                    |track| {
                        format!(
                            "{} — {}",
                            display_title(track),
                            credit_display(&self.controller, entry.track())
                        )
                    },
                );
                self.line_at(out, x, y as u16, &format!("· {label}"), width, false)?;
                y += 1;
            }
        }
        Ok(())
    }

    pub(crate) fn draw_player_page(
        &mut self,
        out: &mut impl Write,
        top: usize,
        height: usize,
        width: usize,
    ) -> std::io::Result<()> {
        let mut y = top;
        let current = self.controller.current_track();
        if let Some(track) = current {
            queue!(out, SetForegroundColor(self.accent()))?;
            self.line(out, y as u16, &display_title(track), width, true)?;
            queue!(out, SetForegroundColor(Color::Reset))?;
            y += 1;
            self.line(
                out,
                y as u16,
                &format!(
                    "{} · {}",
                    self.controller
                        .current_id()
                        .map(|id| credit_display(&self.controller, id))
                        .unwrap_or_default(),
                    display_album(track)
                ),
                width,
                false,
            )?;
            y += 1;
        } else {
            self.line(out, y as u16, "Nothing playing", width, true)?;
            y += 1;
            self.line(
                out,
                y as u16,
                "Select a track in Tracks and press Enter.",
                width,
                false,
            )?;
            y += 1;
        }
        if self.viz_visible && y + 2 < top + height {
            queue!(out, SetForegroundColor(self.accent()))?;
            self.line(
                out,
                y as u16,
                &format!("VISUALIZER · {}", self.viz_mode.label()),
                width,
                true,
            )?;
            queue!(out, SetForegroundColor(Color::Reset))?;
            y += 1;
            let viz_height = (top + height).saturating_sub(y + 4).max(2);
            self.draw_visualizer(out, 0, y as u16, width, viz_height)?;
            y += viz_height;
        }
        let entries = self.controller.queue_entries();
        let current_index = self
            .controller
            .current_queue_entry_id()
            .and_then(|entry| self.controller.queue_entry_index(entry))
            .map_or(0, |index| index + 1);
        let up_next = entries
            .iter()
            .skip(current_index)
            .take((top + height).saturating_sub(y + 1))
            .collect::<Vec<_>>();
        if !up_next.is_empty() {
            queue!(out, SetForegroundColor(self.accent()))?;
            self.line(out, y as u16, "UP NEXT", width, true)?;
            queue!(out, SetForegroundColor(Color::Reset))?;
            y += 1;
            for entry in up_next {
                let label = self.controller.track(entry.track()).map_or_else(
                    || "Missing track".to_owned(),
                    |track| {
                        format!(
                            "{} — {}",
                            display_title(track),
                            credit_display(&self.controller, entry.track())
                        )
                    },
                );
                self.line(out, y as u16, &format!("· {label}"), width, false)?;
                y += 1;
            }
        }
        Ok(())
    }

    pub(crate) fn draw_move_picker(
        &mut self,
        out: &mut impl Write,
        top: usize,
        height: usize,
        width: usize,
    ) -> std::io::Result<()> {
        let targets = self.move_targets();
        if targets.is_empty() {
            self.line(
                out,
                top as u16,
                "No destination albums are available.",
                width,
                false,
            )?;
            return Ok(());
        }
        self.move_cursor = self.move_cursor.min(targets.len().saturating_sub(1));
        for (index, target) in targets.iter().take(height).enumerate() {
            let text = format!(
                "{} {}{}",
                if index == self.move_cursor { ">" } else { " " },
                target.label,
                if target.current { "  [current]" } else { "" }
            );
            let y = (top + index) as u16;
            if index == self.move_cursor {
                queue!(
                    out,
                    MoveTo(self.content_offset as u16, y),
                    SetAttribute(Attribute::Reverse)
                )?;
                self.line(out, y, &text, width, false)?;
                queue!(out, SetAttribute(Attribute::Reset))?;
            } else {
                self.line(out, y, &text, width, false)?;
            }
        }
        Ok(())
    }

    pub(crate) fn draw_artist_deletion(
        &mut self,
        out: &mut impl Write,
        top: usize,
        height: usize,
        width: usize,
    ) -> std::io::Result<()> {
        let Some(plan) = self.artist_deletion.as_ref() else {
            return Ok(());
        };
        let count = plan.owned_tracks.len() + plan.credited_tracks.len();
        self.artist_delete_cursor = self.artist_delete_cursor.min(count.saturating_sub(1));
        let mut top = top;
        let mut height = height;
        if !plan.owned_albums.is_empty()
            || !plan.participant_albums.is_empty()
            || !plan.shared_owned_albums.is_empty()
        {
            let summary = format!(
                "Albums: {} owned ({}) · {} shared participation · {} need ownership transfer · b toggles owned deletion",
                plan.owned_albums.len(),
                if plan.delete_owned_albums {
                    "delete selected"
                } else {
                    "kept/blocked"
                },
                plan.participant_albums.len(),
                plan.shared_owned_albums.len()
            );
            self.line(out, top as u16, &summary, width, false)?;
            top += 1;
            height = height.saturating_sub(1);
        }
        if count == 0 {
            self.line(
                out,
                top as u16,
                "No affected tracks. Review Album associations above; y publishes when ready.",
                width,
                false,
            )?;
            return Ok(());
        }
        for (index, track) in plan
            .owned_tracks
            .iter()
            .chain(plan.credited_tracks.iter())
            .take(height)
            .enumerate()
        {
            let decision = match &track.decision {
                ArtistDeletionDecision::Unresolved => "unresolved".to_owned(),
                ArtistDeletionDecision::Transfer { new_owner, .. } => format!(
                    "transfer → {}",
                    artist_display_name(&self.controller, *new_owner)
                ),
                ArtistDeletionDecision::RemoveCredit { .. } => "remove credit".to_owned(),
                ArtistDeletionDecision::Delete { confirmed: true } => {
                    "DELETE (confirmed)".to_owned()
                }
                ArtistDeletionDecision::Delete { confirmed: false } => {
                    "delete (unconfirmed)".to_owned()
                }
            };
            let ownership = if track.owner_artist_id == plan.artist_id {
                "owned"
            } else {
                "credited"
            };
            let text = format!(
                "{} {} · {} · {} · {}",
                if index == self.artist_delete_cursor {
                    ">"
                } else {
                    " "
                },
                track.title,
                ownership,
                track.album_title,
                decision
            );
            let y = (top + index) as u16;
            if index == self.artist_delete_cursor {
                queue!(
                    out,
                    MoveTo(self.content_offset as u16, y),
                    SetAttribute(Attribute::Reverse)
                )?;
                self.line(out, y, &text, width, false)?;
                queue!(out, SetAttribute(Attribute::Reset))?;
            } else {
                self.line(out, y, &text, width, false)?;
            }
        }
        Ok(())
    }

    pub(crate) fn draw_album_transfer_picker(
        &mut self,
        out: &mut impl Write,
        top: usize,
        height: usize,
        width: usize,
    ) -> std::io::Result<()> {
        let artists = self.album_transfer_artists();
        if artists.is_empty() {
            self.line(
                out,
                top as u16,
                "No other artist is available as a destination.",
                width,
                false,
            )?;
            return Ok(());
        }
        self.album_transfer_artist_cursor = self
            .album_transfer_artist_cursor
            .min(artists.len().saturating_sub(1));
        for (index, artist) in artists.iter().take(height).enumerate() {
            let name = artist_display_name(&self.controller, *artist);
            let text = format!(
                "{} {}",
                if index == self.album_transfer_artist_cursor {
                    ">"
                } else {
                    " "
                },
                name
            );
            let y = (top + index) as u16;
            if index == self.album_transfer_artist_cursor {
                queue!(
                    out,
                    MoveTo(self.content_offset as u16, y),
                    SetAttribute(Attribute::Reverse)
                )?;
                self.line(out, y, &text, width, false)?;
                queue!(out, SetAttribute(Attribute::Reset))?;
            } else {
                self.line(out, y, &text, width, false)?;
            }
        }
        Ok(())
    }

    pub(crate) fn draw_album_transfer_review(
        &mut self,
        out: &mut impl Write,
        top: usize,
        height: usize,
        width: usize,
    ) -> std::io::Result<()> {
        let Some(plan) = self.album_transfer.as_ref() else {
            return Ok(());
        };
        self.album_transfer_cursor = self
            .album_transfer_cursor
            .min(plan.tracks.len().saturating_sub(1));
        for (index, track) in plan.tracks.iter().take(height).enumerate() {
            let credit = if track.requires_credit {
                if track.credit_allowed {
                    "destination credit added"
                } else {
                    "destination credit rejected"
                }
            } else {
                "destination already credited"
            };
            let text = format!(
                "{} {} · {} · {}",
                if index == self.album_transfer_cursor {
                    ">"
                } else {
                    " "
                },
                track.title,
                credit,
                track.track_id
            );
            let y = (top + index) as u16;
            if index == self.album_transfer_cursor {
                queue!(
                    out,
                    MoveTo(self.content_offset as u16, y),
                    SetAttribute(Attribute::Reverse)
                )?;
                self.line(out, y, &text, width, false)?;
                queue!(out, SetAttribute(Attribute::Reset))?;
            } else {
                self.line(out, y, &text, width, false)?;
            }
        }
        Ok(())
    }

    pub(crate) fn draw_artist_owner_picker(
        &mut self,
        out: &mut impl Write,
        top: usize,
        height: usize,
        width: usize,
    ) -> std::io::Result<()> {
        let Some(track) = self.artist_deletion_track() else {
            return Ok(());
        };
        self.artist_owner_cursor = self
            .artist_owner_cursor
            .min(track.eligible_owners.len().saturating_sub(1));
        for (index, artist) in track.eligible_owners.iter().take(height).enumerate() {
            let name = artist_display_name(&self.controller, *artist);
            let text = format!(
                "{} {}",
                if index == self.artist_owner_cursor {
                    ">"
                } else {
                    " "
                },
                name
            );
            let y = (top + index) as u16;
            if index == self.artist_owner_cursor {
                queue!(
                    out,
                    MoveTo(self.content_offset as u16, y),
                    SetAttribute(Attribute::Reverse)
                )?;
                self.line(out, y, &text, width, false)?;
                queue!(out, SetAttribute(Attribute::Reset))?;
            } else {
                self.line(out, y, &text, width, false)?;
            }
        }
        Ok(())
    }

    pub(crate) fn draw_album_participants(
        &mut self,
        out: &mut impl Write,
        top: usize,
        height: usize,
        width: usize,
    ) -> std::io::Result<()> {
        let participants = self.album_participant_ids();
        if participants.is_empty() {
            self.line(
                out,
                top as u16,
                "No Artists participate in this Album. Press a to add one.",
                width,
                false,
            )?;
            return Ok(());
        }
        self.album_participant_cursor = self
            .album_participant_cursor
            .min(participants.len().saturating_sub(1));
        let owner = self.detail.and_then(|detail| match detail {
            Detail::Album(id) => self.controller.album(id).map(|album| album.owner_artist_id),
            _ => None,
        });
        for (index, artist) in participants.iter().take(height).enumerate() {
            let name = artist_display_name(&self.controller, *artist);
            let text = format!(
                "{} {}{}",
                if index == self.album_participant_cursor {
                    ">"
                } else {
                    " "
                },
                name,
                if owner == Some(*artist) {
                    "  [physical owner]"
                } else {
                    ""
                }
            );
            let y = (top + index) as u16;
            if index == self.album_participant_cursor {
                queue!(
                    out,
                    MoveTo(self.content_offset as u16, y),
                    SetAttribute(Attribute::Reverse)
                )?;
                self.line(out, y, &text, width, false)?;
                queue!(out, SetAttribute(Attribute::Reset))?;
            } else {
                self.line(out, y, &text, width, false)?;
            }
        }
        Ok(())
    }

    pub(crate) fn draw_import_participants(
        &mut self,
        out: &mut impl Write,
        top: usize,
        height: usize,
        width: usize,
    ) -> std::io::Result<()> {
        let Some((title, album, owner, participants)) = self.import_review_participant_context()
        else {
            return Ok(());
        };
        let header = format!(
            "{}{}",
            title,
            album
                .as_deref()
                .map(|album| format!(" · {album}"))
                .unwrap_or_else(|| " · no Album".to_owned())
        );
        self.line(out, top as u16, &header, width, true)?;
        let owner_label = owner.map_or_else(
            || "Owner: unresolved".to_owned(),
            |artist| {
                format!(
                    "Physical owner: {}",
                    artist_display_name(&self.controller, artist)
                )
            },
        );
        self.line(out, (top + 1) as u16, &owner_label, width, false)?;
        if participants.is_empty() {
            self.line(
                out,
                (top + 2) as u16,
                "No additional participants. Press a to add an existing Artist.",
                width,
                false,
            )?;
            return Ok(());
        }
        self.import_participant_cursor = self
            .import_participant_cursor
            .min(participants.len().saturating_sub(1));
        for (index, artist) in participants
            .iter()
            .take(height.saturating_sub(2))
            .enumerate()
        {
            let name = artist_display_name(&self.controller, *artist);
            let text = format!(
                "{} {}",
                if index == self.import_participant_cursor {
                    ">"
                } else {
                    " "
                },
                name
            );
            let y = (top + 2 + index) as u16;
            if index == self.import_participant_cursor {
                queue!(
                    out,
                    MoveTo(self.content_offset as u16, y),
                    SetAttribute(Attribute::Reverse)
                )?;
                self.line(out, y, &text, width, false)?;
                queue!(out, SetAttribute(Attribute::Reset))?;
            } else {
                self.line(out, y, &text, width, false)?;
            }
        }
        Ok(())
    }

    pub(crate) fn draw_import_participant_picker(
        &mut self,
        out: &mut impl Write,
        top: usize,
        height: usize,
        width: usize,
    ) -> std::io::Result<()> {
        let artists = self.import_participant_candidates();
        if artists.is_empty() {
            self.line(
                out,
                top as u16,
                "Every existing Artist already participates in this reviewed Album.",
                width,
                false,
            )?;
            return Ok(());
        }
        self.import_participant_pick_cursor = self
            .import_participant_pick_cursor
            .min(artists.len().saturating_sub(1));
        for (index, artist) in artists.iter().take(height).enumerate() {
            let name = artist_display_name(&self.controller, *artist);
            let text = format!(
                "{} {}",
                if index == self.import_participant_pick_cursor {
                    ">"
                } else {
                    " "
                },
                name
            );
            let y = (top + index) as u16;
            if index == self.import_participant_pick_cursor {
                queue!(
                    out,
                    MoveTo(self.content_offset as u16, y),
                    SetAttribute(Attribute::Reverse)
                )?;
                self.line(out, y, &text, width, false)?;
                queue!(out, SetAttribute(Attribute::Reset))?;
            } else {
                self.line(out, y, &text, width, false)?;
            }
        }
        Ok(())
    }

    pub(crate) fn draw_album_participant_picker(
        &mut self,
        out: &mut impl Write,
        top: usize,
        height: usize,
        width: usize,
    ) -> std::io::Result<()> {
        let artists = self.album_participant_candidates();
        if artists.is_empty() {
            self.line(
                out,
                top as u16,
                "Every Artist already participates in this Album.",
                width,
                false,
            )?;
            return Ok(());
        }
        self.album_participant_pick_cursor = self
            .album_participant_pick_cursor
            .min(artists.len().saturating_sub(1));
        for (index, artist) in artists.iter().take(height).enumerate() {
            let name = artist_display_name(&self.controller, *artist);
            let text = format!(
                "{} {}",
                if index == self.album_participant_pick_cursor {
                    ">"
                } else {
                    " "
                },
                name
            );
            let y = (top + index) as u16;
            if index == self.album_participant_pick_cursor {
                queue!(
                    out,
                    MoveTo(self.content_offset as u16, y),
                    SetAttribute(Attribute::Reverse)
                )?;
                self.line(out, y, &text, width, false)?;
                queue!(out, SetAttribute(Attribute::Reset))?;
            } else {
                self.line(out, y, &text, width, false)?;
            }
        }
        Ok(())
    }

    pub(crate) fn draw_artist_album_picker(
        &mut self,
        out: &mut impl Write,
        top: usize,
        height: usize,
        width: usize,
    ) -> std::io::Result<()> {
        let albums = self.artist_transfer_albums();
        let count = albums.len() + 1;
        self.artist_album_cursor = self.artist_album_cursor.min(count.saturating_sub(1));
        for index in 0..count.min(height) {
            let text = if let Some((_id, title)) = albums.get(index) {
                format!(
                    "{} {}",
                    if index == self.artist_album_cursor {
                        ">"
                    } else {
                        " "
                    },
                    title
                )
            } else {
                format!(
                    "{} New album…",
                    if index == self.artist_album_cursor {
                        ">"
                    } else {
                        " "
                    }
                )
            };
            let y = (top + index) as u16;
            if index == self.artist_album_cursor {
                queue!(
                    out,
                    MoveTo(self.content_offset as u16, y),
                    SetAttribute(Attribute::Reverse)
                )?;
                self.line(out, y, &text, width, false)?;
                queue!(out, SetAttribute(Attribute::Reset))?;
            } else {
                self.line(out, y, &text, width, false)?;
            }
        }
        Ok(())
    }

    pub(crate) fn draw_import_album_picker(
        &mut self,
        out: &mut impl Write,
        top: usize,
        height: usize,
        width: usize,
    ) -> std::io::Result<()> {
        let targets = self.import_album_targets();
        if targets.is_empty() {
            self.line(
                out,
                top as u16,
                "No existing albums are available for a fixed-target review.",
                width,
                false,
            )?;
            return Ok(());
        }
        self.import_album_cursor = self
            .import_album_cursor
            .min(targets.len().saturating_sub(1));
        for (index, target) in targets.iter().take(height).enumerate() {
            let text = format!(
                "{} {} · {} · {} · {}",
                if index == self.import_album_cursor {
                    ">"
                } else {
                    " "
                },
                target.title,
                target.owner_name,
                sentence_case(target.release_type.as_str()),
                count_label(target.track_order.len(), "track")
            );
            let y = (top + index) as u16;
            if index == self.import_album_cursor {
                queue!(
                    out,
                    MoveTo(self.content_offset as u16, y),
                    SetAttribute(Attribute::Reverse)
                )?;
                self.line(out, y, &text, width, false)?;
                queue!(out, SetAttribute(Attribute::Reset))?;
            } else {
                self.line(out, y, &text, width, false)?;
            }
        }
        Ok(())
    }

    pub(crate) fn draw_form(
        &self,
        out: &mut impl Write,
        top: usize,
        height: usize,
        width: usize,
    ) -> std::io::Result<()> {
        let Some(form) = self.form.as_ref() else {
            return Ok(());
        };
        let visible = height.saturating_sub(2).max(1);
        let start = form.focus.saturating_sub(visible.saturating_sub(1));
        let mut y = top;
        for (index, field) in form.fields.iter().enumerate().skip(start).take(visible) {
            let marker = if index == form.focus { ">" } else { " " };
            let line = format!(
                "{marker} {:<18} {}",
                format!("{}:", field.label),
                field.value
            );
            if index == form.focus {
                queue!(
                    out,
                    MoveTo(self.content_offset as u16, y as u16),
                    SetAttribute(Attribute::Reverse)
                )?;
                self.line(out, y as u16, &line, width, false)?;
                queue!(out, SetAttribute(Attribute::Reset))?;
            } else {
                self.line(out, y as u16, &line, width, false)?;
            }
            y += 1;
        }
        if y < top + height {
            if let Some(error) = &form.error {
                queue!(out, SetForegroundColor(Color::Red))?;
                self.line(out, y as u16, error, width, false)?;
                queue!(out, SetForegroundColor(Color::Reset))?;
            } else if let Some(field) = form.fields.get(form.focus) {
                self.line(out, y as u16, &format!("· {}", field.hint), width, false)?;
            }
        }
        Ok(())
    }

    pub(crate) fn draw_queue_view(
        &mut self,
        out: &mut impl Write,
        top: usize,
        height: usize,
        width: usize,
    ) -> std::io::Result<()> {
        let entries = self.controller.queue_entries();
        if self.queue_follow
            && let Some(entry) = self.controller.current_queue_entry_id()
            && let Some(index) = self.controller.queue_entry_index(entry)
        {
            self.queue_cursor = index;
        }
        self.queue_cursor = self.queue_cursor.min(entries.len().saturating_sub(1));
        if self.queue_cursor < self.queue_offset {
            self.queue_offset = self.queue_cursor;
        }
        if self.queue_cursor >= self.queue_offset + height {
            self.queue_offset = self.queue_cursor + 1 - height;
        }
        self.queue_offset = self.queue_offset.min(entries.len().saturating_sub(height));
        if entries.is_empty() {
            self.line(
                out,
                top as u16,
                "Queue is empty — press a or x on a track to add it.",
                width,
                false,
            )?;
            return Ok(());
        }
        for (row, entry) in entries
            .iter()
            .skip(self.queue_offset)
            .take(height)
            .enumerate()
        {
            let index = self.queue_offset + row;
            let current = self.controller.current_queue_entry_id() == Some(entry.id());
            let track = self.controller.track(entry.track());
            let mut text = format!(
                "{} {}. {} — {}",
                if index == self.queue_cursor { ">" } else { " " },
                index + 1,
                track.map_or_else(|| "Missing from library".to_owned(), display_title,),
                track.map_or_else(
                    || "unavailable".to_owned(),
                    |_| credit_display(&self.controller, entry.track()),
                ),
            );
            if current {
                text.push_str("  ▶");
            }
            if let Some(label) =
                resource_label(self.controller.track_audio_resource_state(entry.track()))
            {
                text.push_str("  ");
                text.push_str(label);
            }
            let duration = track
                .map(|_| {
                    self.controller
                        .track_duration_hint(entry.track())
                        .map(format_duration)
                        .unwrap_or_else(|| "--:--".to_owned())
                })
                .unwrap_or_default();
            let text = pad_with_right(&text, &duration, width);
            let y = (top + row) as u16;
            if index == self.queue_cursor {
                queue!(
                    out,
                    MoveTo(self.content_offset as u16, y),
                    SetAttribute(Attribute::Reverse)
                )?;
                self.line(out, y, &text, width, false)?;
                queue!(out, SetAttribute(Attribute::Reset))?;
            } else {
                self.line(out, y, &text, width, false)?;
            }
        }
        Ok(())
    }

    pub(crate) fn draw_import_view(
        &mut self,
        out: &mut impl Write,
        top: usize,
        height: usize,
        width: usize,
    ) -> std::io::Result<()> {
        let progress = self.import_progress_snapshot();
        if matches!(
            self.mode,
            Mode::ImportScanning | Mode::ImportPreparing | Mode::ImportPublishing
        ) {
            let stage = match progress.stage {
                ImportStage::Discovering => "Discovering files",
                ImportStage::ReadingMetadata => "Reading local metadata",
                ImportStage::DetectingDuplicates => "Checking duplicates",
                ImportStage::Copying => "Copying selected files",
                ImportStage::WritingCatalogue => "Publishing catalogue",
                ImportStage::Completed => "Completed",
                ImportStage::Cancelled => "Cancelled",
                ImportStage::Failed => "Failed",
                ImportStage::Idle => "Preparing",
            };
            let title = format!(
                "{stage} · {}/{} · Esc cancel · q quit",
                progress.done, progress.total
            );
            self.line(out, top as u16, &title, width, true)?;
            let bar_width = width.saturating_sub(12).max(1);
            let filled = (progress.done.min(progress.total) * bar_width)
                .checked_div(progress.total)
                .unwrap_or(0);
            let bar = format!(
                "[{}{}]",
                "#".repeat(filled),
                "-".repeat(bar_width.saturating_sub(filled))
            );
            self.line(out, (top + 1) as u16, &bar, width, false)?;
            if height > 1 {
                self.line(out, (top + 2) as u16, &progress.message, width, false)?;
            }
            if let Some(ui) = self.import_ui.as_ref()
                && let Some(error) = &ui.error
                && height > 2
            {
                self.line(out, (top + 3) as u16, error, width, false)?;
            }
            return Ok(());
        }
        let (count, issue_count, rows, error) = {
            let Some(ui) = self.import_ui.as_mut() else {
                return Ok(());
            };
            let Some(plan) = ui.plan.as_ref() else {
                return Ok(());
            };
            let count = plan.candidates.len();
            let issue_count = plan.issues.len();
            let rows_height = height.saturating_sub(1).max(1);
            ui.selected = ui.selected.min(count.saturating_sub(1));
            if ui.selected < ui.scroll {
                ui.scroll = ui.selected;
            }
            if ui.selected >= ui.scroll + rows_height {
                ui.scroll = ui.selected + 1 - rows_height;
            }
            ui.scroll = ui.scroll.min(count.saturating_sub(rows_height));
            let rows = plan.candidates[ui.scroll.min(count)..count.min(ui.scroll + rows_height)]
                .iter()
                .enumerate()
                .map(|(row, candidate)| {
                    let index = ui.scroll + row;
                    let marker = match candidate.decision() {
                        ImportDecision::ImportNew => "[import]",
                        ImportDecision::UpdateExisting => "[update]",
                        ImportDecision::Skip => "[ skip ]",
                    };
                    let album = candidate
                        .album()
                        .map(|album| format!(" · {album}"))
                        .unwrap_or_else(|| " · standalone".to_owned());
                    let status = crate::import::candidate_status_detail(candidate.status())
                        .map(|detail| format!(" · {detail}"))
                        .unwrap_or_default();
                    (
                        index == ui.selected,
                        format!(
                            "{} {marker} {} — {}{album}{status}",
                            if index == ui.selected { ">" } else { " " },
                            candidate.title(),
                            candidate.artist_name().unwrap_or("Unknown Artist")
                        ),
                    )
                })
                .collect::<Vec<_>>();
            (count, issue_count, rows, ui.error.clone())
        };
        let title = if issue_count > 0 {
            format!(
                "Import review · {count} track(s) · {issue_count} unreadable · p participants · e edit · A/T/L assets · Enter import · Esc cancel"
            )
        } else {
            format!(
                "Import review · {count} track(s) · p participants · e edit · A/T/L assets · Enter import · Esc cancel"
            )
        };
        self.line(out, top as u16, &title, width, true)?;
        for (row, (selected, text)) in rows.into_iter().enumerate() {
            let y = (top + 1 + row) as u16;
            if selected {
                queue!(
                    out,
                    MoveTo(self.content_offset as u16, y),
                    SetAttribute(Attribute::Reverse)
                )?;
                self.line(out, y, &text, width, false)?;
                queue!(out, SetAttribute(Attribute::Reset))?;
            } else {
                self.line(out, y, &text, width, false)?;
            }
        }
        if let Some(error) = error
            && height > 0
        {
            self.line(out, (top + height) as u16, &error, width, false)?;
        }
        Ok(())
    }

    pub(crate) fn progress_text(&self, width: usize) -> String {
        if width == 0 {
            return String::new();
        }
        let position = self.controller.position();
        let total = self.controller.current_duration();
        let fraction = total
            .filter(|duration| !duration.is_zero())
            .map_or(0.0, |duration| {
                (position.as_secs_f32() / duration.as_secs_f32()).clamp(0.0, 1.0)
            });
        let filled = (fraction * width as f32).round() as usize;
        format!(
            "{}{}",
            "█".repeat(filled.min(width)),
            "░".repeat(width.saturating_sub(filled))
        )
    }

    pub(crate) fn view_title(&self) -> String {
        if let Some(collection) = self.active_collection {
            return format!("{} · {}", collection.label(), collection.description());
        }
        if let Some(detail) = self.detail {
            match detail {
                Detail::Artist(id) => {
                    let name = artist_display_name(&self.controller, id);
                    let tracks = self
                        .controller
                        .tracks()
                        .iter()
                        .filter(|(track, _)| {
                            self.controller.track_artist_id(*track) == Some(id)
                                || self.controller.track_credits(*track).contains(&id)
                        })
                        .count();
                    let mut albums = self.controller.albums_owned_by(id);
                    albums.extend(self.controller.albums_participating_for(id));
                    albums.extend(self.controller.albums_credited_for(id));
                    albums.sort_by_key(|album| album.get());
                    albums.dedup();
                    let albums = albums.len();
                    return format!(
                        "Artist · {name} · {} · {}",
                        count_label(albums, "album"),
                        count_label(tracks, "track")
                    );
                }
                Detail::Album(id) => {
                    if let Some(album) = self.controller.album(id) {
                        let owner = artist_display_name(&self.controller, album.owner_artist_id);
                        let participants = album
                            .participant_artist_ids
                            .iter()
                            .map(|artist| artist_display_name(&self.controller, *artist))
                            .collect::<Vec<_>>();
                        return format!(
                            "Album · {} · {owner} · {} · {} track(s) · participants: {}",
                            album.title,
                            sentence_case(album.release_type.as_str()),
                            album.track_order.len(),
                            if participants.is_empty() {
                                "none".to_owned()
                            } else {
                                participants.join(", ")
                            }
                        );
                    }
                }
                Detail::Playlist(id) => {
                    if let Some(playlist) = self.controller.playlist(id) {
                        return format!(
                            "Playlist · {} · {} track(s) · Enter play · d remove · c clear · R rename · x delete",
                            playlist.name,
                            playlist.track_ids.len()
                        );
                    }
                }
            }
        }
        match self.view {
            View::Home => format!(
                "Home · {} · {} · Enter opens a collection",
                count_label(self.controller.tracks().len(), "track"),
                count_label(self.controller.artists().len(), "artist")
            ),
            View::Tracks => {
                let count = self.view_rows().len();
                if self.favorites_only {
                    format!("Tracks · favorites · {}", count_label(count, "track"))
                } else {
                    format!("Tracks · {}", count_label(count, "track"))
                }
            }
            View::Artists => format!(
                "Artists · {} · Enter opens albums and tracks",
                count_label(self.view_rows().len(), "artist")
            ),
            View::Albums => format!(
                "Albums · {} · Enter opens the track listing",
                count_label(self.view_rows().len(), "album")
            ),
            View::Playlists => "Playlists · N new · Enter open · R rename · x delete".to_owned(),
            View::Collections => "Collections · Enter filters Tracks".to_owned(),
            View::Lyrics => format!(
                "Lyrics library · {} track(s) · Enter reads",
                self.view_rows().len()
            ),
            View::Settings => "Settings · Enter toggles · d refreshes audio devices".to_owned(),
        }
    }

    pub(crate) fn row_text(&self, row: Row, width: usize) -> String {
        let current = self.controller.current_id();
        match row {
            Row::Track(id) | Row::LyricsTrack(id) => {
                let Some(track) = self.controller.track(id) else {
                    return "Missing track".to_owned();
                };
                let favorite = self
                    .controller
                    .rating(id)
                    .is_some_and(|rating| rating.favorite);
                let stars = self
                    .controller
                    .rating(id)
                    .and_then(|rating| rating.rating)
                    .map(|rating| format!("★{rating}"))
                    .unwrap_or_default();
                let marker = if current == Some(id) { "▶" } else { " " };
                let favorite_marker = if favorite { "♥" } else { " " };
                let mut text = format!(
                    "{marker}{favorite_marker} {}{}  · {}  · {}{}",
                    track.title(),
                    if self.controller.track_album_id(id).is_none() {
                        "  [standalone]"
                    } else {
                        ""
                    },
                    credit_display(&self.controller, id),
                    display_album(track),
                    if stars.is_empty() {
                        String::new()
                    } else {
                        format!("  {stars}")
                    }
                );
                if matches!(row, Row::LyricsTrack(_)) {
                    let kind = self
                        .controller
                        .track_lyrics(id)
                        .and_then(|raw| flux_app::LyricsDocument::parse(&raw).ok())
                        .map(|document| match document.kind() {
                            flux_app::LyricsKind::Synced => "synced",
                            flux_app::LyricsKind::Plain => "plain",
                        })
                        .unwrap_or("lyrics");
                    text.push_str(&format!("  [{kind}]"));
                }
                if !is_track_playable(track) {
                    text.push_str("  [not playable]");
                }
                if let Some(label) = resource_label(self.controller.track_audio_resource_state(id))
                {
                    text.push_str("  ");
                    text.push_str(label);
                }
                let duration = self
                    .controller
                    .track_duration_hint(id)
                    .map(format_duration)
                    .unwrap_or_else(|| "--:--".to_owned());
                pad_with_right(&text, &duration, width)
            }
            Row::Artist(id) => {
                if self.controller.artist(id).is_none() {
                    return "Missing artist".to_owned();
                }
                let tracks = self
                    .controller
                    .tracks()
                    .iter()
                    .filter(|(track, _)| {
                        self.controller.track_artist_id(*track) == Some(id)
                            || self.controller.track_credits(*track).contains(&id)
                    })
                    .count();
                let mut albums = self.controller.albums_owned_by(id);
                albums.extend(self.controller.albums_participating_for(id));
                albums.extend(self.controller.albums_credited_for(id));
                albums.sort_by_key(|album| album.get());
                albums.dedup();
                let albums = albums.len();
                pad_with_right(
                    &format!(
                        "{}  · {} album(s) · {} track(s)",
                        artist_display_name(&self.controller, id),
                        albums,
                        tracks
                    ),
                    "",
                    width,
                )
            }
            Row::Album(id) => {
                let Some(album) = self.controller.album(id) else {
                    return "Missing album".to_owned();
                };
                let owner = artist_display_name(&self.controller, album.owner_artist_id);
                let mut text = format!(
                    "{}  · {owner}  · {}  · {} track(s)  · {} participant(s)",
                    album.title,
                    sentence_case(album.release_type.as_str()),
                    album.track_order.len(),
                    album.participant_artist_ids.len()
                );
                if album.cover.is_some() {
                    text.push_str("  [cover]");
                }
                pad_with_right(&text, "", width)
            }
            Row::Playlist(id) => {
                let Some(playlist) = self.controller.playlist(id) else {
                    return "Missing playlist".to_owned();
                };
                pad_with_right(
                    &format!("{}  · {} track(s)", playlist.name, playlist.track_ids.len()),
                    "",
                    width,
                )
            }
            Row::Collection(collection) => pad_with_right(
                &if self.view == View::Home {
                    collection.label().to_owned()
                } else {
                    format!("{}  · {}", collection.label(), collection.description())
                },
                &format!(
                    "{}",
                    self.controller.smart_collection_tracks(collection).len()
                ),
                width,
            ),
            Row::Setting(setting) => {
                let value = match setting {
                    SettingRow::Layout => self.layout.label().to_owned(),
                    SettingRow::Visualizer => {
                        if self.viz_visible {
                            "Shown".to_owned()
                        } else {
                            "Hidden".to_owned()
                        }
                    }
                    SettingRow::VisualizationMode => self.viz_mode.label().to_owned(),
                    SettingRow::FollowPlayback => {
                        if self.follow_lyrics {
                            "On".to_owned()
                        } else {
                            "Off".to_owned()
                        }
                    }
                    SettingRow::ReducedMotion => {
                        if self.controller.reduced_motion() {
                            "On".to_owned()
                        } else {
                            "Off".to_owned()
                        }
                    }
                    SettingRow::RefreshDevices => {
                        if self.audio_loading {
                            "Refreshing…".to_owned()
                        } else {
                            format!("{} found", self.audio_devices.len())
                        }
                    }
                    SettingRow::LibrarySetup => "Open".to_owned(),
                };
                pad_with_right(&format!("{}  · {}", setting.label(), value), "", width)
            }
            Row::AudioDevice(index) => {
                let (name, id, default) = match index {
                    None => ("System default output".to_owned(), None, true),
                    Some(index) => match self.audio_devices.get(index) {
                        Some(device) => (device.name.clone(), device.id.clone(), device.is_default),
                        None => return "Missing audio device".to_owned(),
                    },
                };
                let active = self.controller.selected_audio_device().map(str::to_owned) == id;
                let duplicate_name = self
                    .audio_devices
                    .iter()
                    .filter(|device| device.name == name)
                    .count()
                    > 1;
                let mut text = name;
                if default {
                    text.push_str("  · system default");
                }
                if active {
                    text.push_str("  · active");
                }
                if let Some(id) = id
                    && duplicate_name
                {
                    text.push_str(&format!("  [{id}]"));
                }
                pad_with_right(&text, "", width)
            }
        }
    }

    pub(crate) fn help_line(&self) -> String {
        if let Some(detail) = self.detail {
            return match detail {
                Detail::Artist(_) => "↑/↓ select · Enter opens album/track · Y edit · Delete removes an empty artist · Esc back".to_owned(),
                Detail::Album(_) => "↑/↓ select · Enter play · Z edit · Alt+p participants · Ctrl+↑/↓ reorder · Delete removes a track/empty album · Esc back".to_owned(),
                Detail::Playlist(_) => "↑/↓ select · Enter play · l play all · Alt+s shuffle · d remove · Ctrl+↑/↓ reorder · c clear · R rename · Esc back".to_owned(),
            };
        }
        match self.view {
            View::Home => "↑/↓ select · Enter opens a collection · Tab views · / search · ? help".to_owned(),
            View::Tracks => "↑/↓ move · Enter play · a queue · x next · e edit · Alt+m move · Delete delete · f favorite · 0–5 rate · / search".to_owned(),
            View::Artists => "↑/↓ select · Enter opens artist · Y edit · P create · Esc back · Tab views".to_owned(),
            View::Albums => "↑/↓ select · Enter opens album · Z edit · Esc back · Tab views".to_owned(),
            View::Playlists => "↑/↓ select · Enter open · N new · R rename · x delete · Esc back".to_owned(),
            View::Collections => "↑/↓ select · Enter filters Tracks · Esc back · Tab views".to_owned(),
            View::Lyrics => "↑/↓ select · Enter reads lyrics · y current track · Esc back · Tab views".to_owned(),
            View::Settings => "↑/↓ select · Enter toggles · d refresh devices · Tab views · ? help".to_owned(),
        }
    }

    pub(crate) fn now_playing_line(&self, _width: usize) -> String {
        let state_icon = match self.controller.player_state() {
            PlaybackState::Playing => "▶",
            PlaybackState::Paused => "⏸",
            PlaybackState::Stopped => "■",
        };
        let volume = (self.controller.volume() * 100.0).round() as u32;
        let crossfade = if self.controller.crossfade_enabled() {
            format!(
                "Xfade {:.1}s",
                self.controller.crossfade_duration_ms() as f64 / 1_000.0
            )
        } else {
            "Xfade off".to_owned()
        };
        match self.controller.current_track() {
            Some(track) => format!(
                "{state_icon} {} — {}    Vol {volume}%    {crossfade}",
                track.title(),
                self.controller
                    .current_id()
                    .map(|id| credit_display(&self.controller, id))
                    .unwrap_or_default(),
            ),
            None if self.controller.current_queue_entry_id().is_some() => {
                format!(
                    "{state_icon} Queue entry missing from the library    Vol {volume}%    {crossfade}"
                )
            }
            None => format!("{state_icon} Nothing selected    Vol {volume}%    {crossfade}"),
        }
    }

    /// Persistent destination rail width, or zero when the terminal should
    /// keep the compact tab layout. Modal workflows hide the rail so their
    /// content gets the full width.
    pub(crate) fn sidebar_width(&self, width: usize, height: usize) -> usize {
        let browsing = matches!(
            self.mode,
            Mode::Normal | Mode::InfoView | Mode::QueueView | Mode::LyricsView
        );
        if browsing
            && self.layout != LayoutMode::Compact
            && self.layout != LayoutMode::Visualizer
            && width >= 92
            && height >= 18
        {
            (width / 5).clamp(18, 24)
        } else {
            0
        }
    }

    pub(crate) fn draw_sidebar(
        &mut self,
        out: &mut impl Write,
        top: usize,
        height: usize,
        width: usize,
        content_width: usize,
    ) -> std::io::Result<()> {
        if width < 12 || height == 0 {
            return Ok(());
        }
        let mut y = top;
        queue!(out, SetForegroundColor(self.accent()))?;
        self.line_raw(out, 1, y as u16, "FLUX", width.saturating_sub(1), true)?;
        queue!(out, SetForegroundColor(Color::Reset))?;
        y += 2;
        if y < top + height {
            queue!(out, SetForegroundColor(Color::DarkGrey))?;
            self.line_raw(out, 1, y as u16, "LIBRARY", width.saturating_sub(1), false)?;
            queue!(out, SetForegroundColor(Color::Reset))?;
            y += 1;
        }
        for view in View::ALL {
            if y >= top + height {
                break;
            }
            let active = view == self.view;
            if active {
                queue!(out, SetForegroundColor(self.accent()))?;
            } else {
                queue!(out, SetForegroundColor(Color::Grey))?;
            }
            let label = format!("{} {}", if active { "▸" } else { " " }, view.label());
            self.line_raw(out, 1, y as u16, &label, width.saturating_sub(1), active)?;
            queue!(out, SetForegroundColor(Color::Reset))?;
            y += 1;
        }
        // Now-playing block anchored to the bottom of the rail. When the
        // content side panel already owns now-playing context, keep the rail
        // quieter and avoid duplicating the same metadata in two corners.
        if self.side_panel_width(content_width, height) == 0
            && let Some(track) = self.controller.current_track()
        {
            let block_top = (top + height).saturating_sub(4);
            if block_top > y {
                queue!(out, SetForegroundColor(self.accent()))?;
                self.line_raw(
                    out,
                    1,
                    block_top as u16,
                    "NOW PLAYING",
                    width.saturating_sub(1),
                    true,
                )?;
                queue!(out, SetForegroundColor(Color::Reset))?;
                self.line_raw(
                    out,
                    1,
                    (block_top + 1) as u16,
                    &truncate_to_width(&display_title(track), width.saturating_sub(2)),
                    width.saturating_sub(1),
                    true,
                )?;
                self.line_raw(
                    out,
                    1,
                    (block_top + 2) as u16,
                    &truncate_to_width(
                        &self
                            .controller
                            .current_id()
                            .map(|id| credit_display(&self.controller, id))
                            .unwrap_or_default(),
                        width.saturating_sub(2),
                    ),
                    width.saturating_sub(1),
                    false,
                )?;
                self.line_raw(
                    out,
                    1,
                    (block_top + 3) as u16,
                    &truncate_to_width(&display_album(track), width.saturating_sub(2)),
                    width.saturating_sub(1),
                    false,
                )?;
            }
        }

        // A restrained boundary between navigation and content.
        queue!(out, SetForegroundColor(Color::DarkGrey))?;
        for row in top..(top + height).min(top + height) {
            queue!(out, MoveTo((width + 1) as u16, row as u16), Print("│"))?;
        }
        queue!(out, SetForegroundColor(Color::Reset))?;
        let _ = content_width;
        Ok(())
    }

    pub(crate) fn draw_now_playing_summary(
        &self,
        out: &mut impl Write,
        y: usize,
        width: usize,
    ) -> std::io::Result<()> {
        // The sidebar owns title/artist/time; this line carries transport
        // state only, avoiding a second copy of the same metadata.
        let state = match self.controller.player_state() {
            PlaybackState::Playing => "Playing",
            PlaybackState::Paused => "Paused",
            PlaybackState::Stopped => "Stopped",
        };
        let volume = (self.controller.volume() * 100.0).round() as u32;
        let crossfade = if self.controller.crossfade_enabled() {
            format!(
                "Xfade {:.1}s",
                self.controller.crossfade_duration_ms() as f64 / 1_000.0
            )
        } else {
            "Xfade off".to_owned()
        };
        let audio = match self.controller.audio_status() {
            AudioStatus::Ready => "",
            AudioStatus::BuildWithoutBackend => " · no audio backend",
            AudioStatus::DeviceUnavailable(_) => " · audio unavailable",
            AudioStatus::Recovering(_) => " · audio recovering",
        };
        let line = format!(
            "{state}{audio} · Vol {volume}% · {crossfade} · {} layout",
            self.layout.label()
        );
        self.line(out, y as u16, &line, width, false)
    }

    pub(crate) fn draw_timeline(
        &self,
        out: &mut impl Write,
        y: u16,
        width: usize,
    ) -> std::io::Result<()> {
        let state = match self.controller.player_state() {
            PlaybackState::Playing => "▶",
            PlaybackState::Paused => "⏸",
            PlaybackState::Stopped => "■",
        };
        let elapsed = format_duration(self.controller.position());
        let total = self
            .controller
            .current_duration()
            .or_else(|| {
                self.controller
                    .current_id()
                    .and_then(|id| self.controller.track_duration_hint(id))
            })
            .map(format_duration)
            .unwrap_or_else(|| "--:--".to_owned());
        let used = display_width(state) + display_width(&elapsed) + display_width(&total) + 4;
        let bar_width = width.saturating_sub(used).max(4);
        let line = format!(
            "{state} {elapsed} {} {total}",
            self.progress_text(bar_width)
        );
        queue!(out, SetForegroundColor(self.accent()))?;
        self.line(out, y, &line, width, false)?;
        queue!(out, SetForegroundColor(Color::Reset))?;
        Ok(())
    }

    pub(crate) fn line(
        &self,
        out: &mut impl Write,
        y: u16,
        text: &str,
        width: usize,
        bold: bool,
    ) -> std::io::Result<()> {
        self.line_raw(out, self.content_offset, y, text, width, bold)
    }

    pub(crate) fn line_absolute(
        &self,
        out: &mut impl Write,
        y: u16,
        text: &str,
        width: usize,
        bold: bool,
    ) -> std::io::Result<()> {
        self.line_raw(out, 0, y, text, width, bold)
    }

    pub(crate) fn line_at(
        &self,
        out: &mut impl Write,
        x: usize,
        y: u16,
        text: &str,
        width: usize,
        bold: bool,
    ) -> std::io::Result<()> {
        self.line_raw(out, self.content_offset + x, y, text, width, bold)
    }

    fn line_raw(
        &self,
        out: &mut impl Write,
        x: usize,
        y: u16,
        text: &str,
        width: usize,
        bold: bool,
    ) -> std::io::Result<()> {
        if width == 0 {
            return Ok(());
        }
        let text = truncate_to_width(text, width);
        queue!(out, MoveTo(x as u16, y), Clear(ClearType::UntilNewLine))?;
        if bold {
            queue!(
                out,
                SetAttribute(Attribute::Bold),
                Print(text),
                SetAttribute(Attribute::Reset)
            )?;
        } else {
            queue!(out, Print(text))?;
        }
        Ok(())
    }

    pub(crate) fn accent(&self) -> Color {
        Color::Rgb {
            r: 0xff,
            g: 0x66,
            b: 0xcc,
        }
    }

    pub(crate) fn update_lyrics_follow(&mut self) {
        if !self.follow_lyrics || !self.lyrics_follow_ready {
            return;
        }
        let Some(id) = self.lyrics_track else {
            return;
        };
        if self.controller.current_id() != Some(id) {
            return;
        }
        let position = self
            .controller
            .position()
            .as_millis()
            .min(u128::from(u64::MAX)) as u64;
        let mut target = None;
        for (index, timestamp) in self.lyrics_timestamps.iter().enumerate() {
            if let Some(timestamp) = timestamp
                && *timestamp <= position
            {
                target = Some(index);
            }
        }
        if let Some(index) = target {
            self.lyrics_scroll = index.saturating_sub(2);
        }
    }
}
