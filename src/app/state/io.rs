//! External I/O deck creation and stream library mutations.

use super::super::VardaApp;
use crate::engine::{CommandResult, ErrorCode};

impl VardaApp {
    pub fn cmd_add_ndi_deck(&mut self, channel_uuid: &str, source_name: &str) -> CommandResult {
        let channel_idx = match self.resolve_channel(channel_uuid) {
            Ok(idx) => idx,
            Err(e) => return e.into(),
        };
        match self
            .external_io
            .ndi_manager
            .start_receive(source_name, &self.context.device)
        {
            Some(receiver_idx) => {
                let (src_w, src_h) = self
                    .external_io
                    .ndi_manager
                    .receiver_dimensions(receiver_idx)
                    .unwrap_or((1920, 1080));
                match crate::deck::Deck::new_from_ndi(
                    &self.context,
                    receiver_idx,
                    source_name,
                    src_w,
                    src_h,
                    self.render_width,
                    self.render_height,
                ) {
                    Ok(mut deck) => {
                        self.add_default_effects(&mut deck);
                        // A keyed graphic sent over NDI shows what is under
                        // it where it is clear, as it does in vMix.
                        deck.set_transparent(true);
                        let uuid = deck.uuid().to_string();
                        if let Some(ch) = self.mixer.channel_mut(channel_idx) {
                            ch.add_deck(deck);
                            CommandResult::OkWithId { uuid }
                        } else {
                            CommandResult::Err {
                                code: ErrorCode::NotFound,
                                message: "Channel not found".into(),
                            }
                        }
                    }
                    Err(e) => CommandResult::Err {
                        code: ErrorCode::InternalError,
                        message: e.to_string(),
                    },
                }
            }
            None => CommandResult::Err {
                code: ErrorCode::InvalidInput,
                message: format!("Failed to start NDI receive for '{source_name}'"),
            },
        }
    }

    pub fn cmd_add_syphon_deck(&mut self, channel_uuid: &str, server_name: &str) -> CommandResult {
        #[cfg(target_os = "macos")]
        let channel_idx = match self.resolve_channel(channel_uuid) {
            Ok(idx) => idx,
            Err(e) => return e.into(),
        };
        #[cfg(target_os = "macos")]
        {
            // Idempotency: if this channel already carries a Syphon deck for this
            // server, do nothing. An external controller may re-subscribe on every
            // reconnect, and our own reconcile may also bind it — both must
            // converge to a single deck, not stack duplicates.
            let display_name = format!("🔗 {server_name}");
            if let Some(ch) = self.mixer.channels().get(channel_idx) {
                if ch
                    .decks
                    .iter()
                    .any(|s| s.deck.source_name() == display_name)
                {
                    log::debug!(
                        "Syphon deck '{server_name}' already present on channel {channel_idx}; add is a no-op"
                    );
                    return CommandResult::Ok;
                }
            }
            match self
                .external_io
                .syphon_manager
                .start_receive(server_name, &self.context.device)
            {
                Some(client_idx) => {
                    let (src_w, src_h) = self
                        .external_io
                        .syphon_manager
                        .client_dimensions(client_idx)
                        .unwrap_or((1920, 1080));
                    match crate::deck::Deck::new_from_syphon(
                        &self.context,
                        client_idx,
                        server_name,
                        src_w,
                        src_h,
                        self.render_width,
                        self.render_height,
                    ) {
                        Ok(mut deck) => {
                            self.add_default_effects(&mut deck);
                            let uuid = deck.uuid().to_string();
                            if let Some(ch) = self.mixer.channel_mut(channel_idx) {
                                ch.add_deck(deck);
                                CommandResult::OkWithId { uuid }
                            } else {
                                CommandResult::Err {
                                    code: ErrorCode::NotFound,
                                    message: "Channel not found".into(),
                                }
                            }
                        }
                        Err(e) => CommandResult::Err {
                            code: ErrorCode::InternalError,
                            message: e.to_string(),
                        },
                    }
                }
                None => CommandResult::Err {
                    code: ErrorCode::InvalidInput,
                    message: format!("Failed to start Syphon receive for '{server_name}'"),
                },
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (channel_uuid, server_name);
            CommandResult::Err {
                code: ErrorCode::Unavailable,
                message: "Syphon is only available on macOS".into(),
            }
        }
    }

    /// Add a stream input of `url`, asked for as `asked` — read by its
    /// address when that is plainly another kind (see
    /// `stream::protocol_for`): a camera's `rtsp://` address added from the
    /// RTMP tab is the camera's stream, not an RTMP input listening for it.
    ///
    /// Refused when the address is in the show already with the OTHER end
    /// calling — listened on where this asks to call it, or called where
    /// this asks to listen: the inputs of one address share one receiver
    /// (and one strip of sound), so the new one would silently be the old
    /// one's (Max5, 9 Dec 2026). Any other second input of an address
    /// shares its receiver, as it always has.
    pub fn cmd_add_stream_deck(
        &mut self,
        channel_uuid: &str,
        url: &str,
        asked: &crate::stream::StreamProtocol,
    ) -> CommandResult {
        use crate::stream::{RtmpMode, SrtMode, StreamProtocol};
        let kind = crate::stream::protocol_for(url, asked.clone());
        if kind != *asked {
            log::info!("Stream input '{url}': asked for as {asked:?}, read by its address — what it is");
        }
        let listens = |p: &StreamProtocol| {
            matches!(
                p,
                StreamProtocol::Srt {
                    mode: SrtMode::Listener
                } | StreamProtocol::Rtmp {
                    mode: RtmpMode::Listen
                }
            )
        };
        if let Some(has) = self.external_io.stream_manager.in_use_as(url) {
            if listens(has) != listens(&kind) {
                let (is, asked) = if listens(has) {
                    ("listened on", "called")
                } else {
                    ("called", "listened on")
                };
                return CommandResult::Err {
                    code: ErrorCode::InvalidInput,
                    message: format!(
                        "{url} is in the show already, {is} — it cannot be {asked} beside that. \
                         Take the input that has it off first, or add it the same way"
                    ),
                };
            }
        }
        match kind {
            StreamProtocol::Srt { mode } => self.cmd_add_srt_deck(channel_uuid, url, mode),
            StreamProtocol::Rtmp { mode } => self.cmd_add_rtmp_deck(channel_uuid, url, mode),
            StreamProtocol::Hls => self.cmd_add_hls_deck(channel_uuid, url),
            StreamProtocol::Dash => self.cmd_add_dash_deck(channel_uuid, url),
        }
    }

    pub fn cmd_add_srt_deck(
        &mut self,
        channel_uuid: &str,
        url: &str,
        mode: crate::stream::SrtMode,
    ) -> CommandResult {
        let channel_idx = match self.resolve_channel(channel_uuid) {
            Ok(idx) => idx,
            Err(e) => return e.into(),
        };
        match self
            .external_io
            .stream_manager
            .start_srt_receive(url, mode, &self.context.device)
        {
            Some(receiver_idx) => {
                let (src_w, src_h) = self
                    .external_io
                    .stream_manager
                    .receiver_dimensions(receiver_idx)
                    .unwrap_or((1920, 1080));
                let listens = self
                    .external_io
                    .stream_manager
                    .receiver_listens(receiver_idx);
                match crate::deck::Deck::new_from_srt(
                    &self.context,
                    receiver_idx,
                    url,
                    src_w,
                    src_h,
                    self.render_width,
                    self.render_height,
                )
                .map(|deck| deck.listening(listens))
                {
                    Ok(mut deck) => {
                        self.add_default_effects(&mut deck);
                        // A keyed graphic sent over NDI shows what is under
                        // it where it is clear, as it does in vMix.
                        deck.set_transparent(true);
                        let uuid = deck.uuid().to_string();
                        if let Some(ch) = self.mixer.channel_mut(channel_idx) {
                            ch.add_deck(deck);
                            CommandResult::OkWithId { uuid }
                        } else {
                            CommandResult::Err {
                                code: ErrorCode::NotFound,
                                message: "Channel not found".into(),
                            }
                        }
                    }
                    Err(e) => CommandResult::Err {
                        code: ErrorCode::InternalError,
                        message: e.to_string(),
                    },
                }
            }
            None => CommandResult::Err {
                code: ErrorCode::InvalidInput,
                message: format!("Failed to start SRT receive for '{url}'"),
            },
        }
    }

    pub fn cmd_add_hls_deck(&mut self, channel_uuid: &str, url: &str) -> CommandResult {
        let channel_idx = match self.resolve_channel(channel_uuid) {
            Ok(idx) => idx,
            Err(e) => return e.into(),
        };
        match self.external_io.stream_manager.start_receive(
            url,
            crate::stream::StreamProtocol::Hls,
            &self.context.device,
        ) {
            Some(receiver_idx) => {
                let (src_w, src_h) = self
                    .external_io
                    .stream_manager
                    .receiver_dimensions(receiver_idx)
                    .unwrap_or((1920, 1080));
                match crate::deck::Deck::new_from_hls(
                    &self.context,
                    receiver_idx,
                    url,
                    src_w,
                    src_h,
                    self.render_width,
                    self.render_height,
                ) {
                    Ok(mut deck) => {
                        self.add_default_effects(&mut deck);
                        // A keyed graphic sent over NDI shows what is under
                        // it where it is clear, as it does in vMix.
                        deck.set_transparent(true);
                        let uuid = deck.uuid().to_string();
                        if let Some(ch) = self.mixer.channel_mut(channel_idx) {
                            ch.add_deck(deck);
                            CommandResult::OkWithId { uuid }
                        } else {
                            CommandResult::Err {
                                code: ErrorCode::NotFound,
                                message: "Channel not found".into(),
                            }
                        }
                    }
                    Err(e) => CommandResult::Err {
                        code: ErrorCode::InternalError,
                        message: e.to_string(),
                    },
                }
            }
            None => CommandResult::Err {
                code: ErrorCode::InvalidInput,
                message: format!("Failed to start HLS receive for '{url}'"),
            },
        }
    }

    pub fn cmd_add_html_deck(&mut self, channel_uuid: &str, url: &str) -> CommandResult {
        let channel_idx = match self.resolve_channel(channel_uuid) {
            Ok(idx) => idx,
            Err(e) => return e.into(),
        };
        // Without the browser (a build without `html`, or it turned off) a
        // page would be an empty layer, added without a word: refused, and
        // why said. A show holding one still opens, its layer empty.
        if !self.external_io.html_manager.is_available() {
            return CommandResult::Err {
                code: ErrorCode::InvalidInput,
                message: "Web pages are not in this build of Nida (it has no browser): show the \
                          page with Desktop Capture, or use a picture"
                    .into(),
            };
        }
        match self.external_io.html_manager.start_render(
            url,
            self.render_width,
            self.render_height,
            &self.context.device,
        ) {
            Some(instance_idx) => {
                let (src_w, src_h) = self
                    .external_io
                    .html_manager
                    .instance_dimensions(instance_idx)
                    .unwrap_or((1920, 1080));
                match crate::deck::Deck::new_from_html(
                    &self.context,
                    instance_idx,
                    url,
                    src_w,
                    src_h,
                    self.render_width,
                    self.render_height,
                ) {
                    Ok(mut deck) => {
                        self.add_default_effects(&mut deck);
                        // A keyed graphic sent over NDI shows what is under
                        // it where it is clear, as it does in vMix.
                        deck.set_transparent(true);
                        let uuid = deck.uuid().to_string();
                        if let Some(ch) = self.mixer.channel_mut(channel_idx) {
                            ch.add_deck(deck);
                            CommandResult::OkWithId { uuid }
                        } else {
                            CommandResult::Err {
                                code: ErrorCode::NotFound,
                                message: "Channel not found".into(),
                            }
                        }
                    }
                    Err(e) => CommandResult::Err {
                        code: ErrorCode::InternalError,
                        message: e.to_string(),
                    },
                }
            }
            None => CommandResult::Err {
                code: ErrorCode::InvalidInput,
                message: format!("Failed to start HTML render for '{url}'"),
            },
        }
    }

    /// Reload the HTML deck at `(channel_idx, deck_idx)`, re-fetching its URL.
    pub fn cmd_reload_html_deck(&mut self, deck_uuid: &str) -> CommandResult {
        let (channel_idx, deck_idx) = match self.resolve_deck(deck_uuid) {
            Ok(loc) => loc,
            Err(e) => return e.into(),
        };
        let kind = self
            .mixer
            .channels()
            .get(channel_idx)
            .and_then(|ch| ch.decks.get(deck_idx))
            .map(|slot| slot.deck.external_source_kind());
        match kind {
            Some(Some(crate::deck::ExternalSourceKind::Html(idx))) => {
                self.external_io.html_manager.reload(idx);
                CommandResult::Ok
            }
            _ => CommandResult::Err {
                code: ErrorCode::InvalidInput,
                message: "Deck is not an HTML source".into(),
            },
        }
    }

    pub fn cmd_add_dash_deck(&mut self, channel_uuid: &str, url: &str) -> CommandResult {
        let channel_idx = match self.resolve_channel(channel_uuid) {
            Ok(idx) => idx,
            Err(e) => return e.into(),
        };
        match self.external_io.stream_manager.start_receive(
            url,
            crate::stream::StreamProtocol::Dash,
            &self.context.device,
        ) {
            Some(receiver_idx) => {
                let (src_w, src_h) = self
                    .external_io
                    .stream_manager
                    .receiver_dimensions(receiver_idx)
                    .unwrap_or((1920, 1080));
                match crate::deck::Deck::new_from_dash(
                    &self.context,
                    receiver_idx,
                    url,
                    src_w,
                    src_h,
                    self.render_width,
                    self.render_height,
                ) {
                    Ok(mut deck) => {
                        self.add_default_effects(&mut deck);
                        // A keyed graphic sent over NDI shows what is under
                        // it where it is clear, as it does in vMix.
                        deck.set_transparent(true);
                        let uuid = deck.uuid().to_string();
                        if let Some(ch) = self.mixer.channel_mut(channel_idx) {
                            ch.add_deck(deck);
                            CommandResult::OkWithId { uuid }
                        } else {
                            CommandResult::Err {
                                code: ErrorCode::NotFound,
                                message: "Channel not found".into(),
                            }
                        }
                    }
                    Err(e) => CommandResult::Err {
                        code: ErrorCode::InternalError,
                        message: e.to_string(),
                    },
                }
            }
            None => CommandResult::Err {
                code: ErrorCode::InvalidInput,
                message: format!("Failed to start DASH receive for '{url}'"),
            },
        }
    }

    pub fn cmd_add_rtmp_deck(
        &mut self,
        channel_uuid: &str,
        url: &str,
        mode: crate::stream::RtmpMode,
    ) -> CommandResult {
        let channel_idx = match self.resolve_channel(channel_uuid) {
            Ok(idx) => idx,
            Err(e) => return e.into(),
        };
        match self
            .external_io
            .stream_manager
            .start_rtmp_receive(url, mode, &self.context.device)
        {
            Some(receiver_idx) => {
                let (src_w, src_h) = self
                    .external_io
                    .stream_manager
                    .receiver_dimensions(receiver_idx)
                    .unwrap_or((1920, 1080));
                let listens = self
                    .external_io
                    .stream_manager
                    .receiver_listens(receiver_idx);
                match crate::deck::Deck::new_from_rtmp(
                    &self.context,
                    receiver_idx,
                    url,
                    src_w,
                    src_h,
                    self.render_width,
                    self.render_height,
                )
                .map(|deck| deck.listening(listens))
                {
                    Ok(mut deck) => {
                        self.add_default_effects(&mut deck);
                        // A keyed graphic sent over NDI shows what is under
                        // it where it is clear, as it does in vMix.
                        deck.set_transparent(true);
                        let uuid = deck.uuid().to_string();
                        if let Some(ch) = self.mixer.channel_mut(channel_idx) {
                            ch.add_deck(deck);
                            CommandResult::OkWithId { uuid }
                        } else {
                            CommandResult::Err {
                                code: ErrorCode::NotFound,
                                message: "Channel not found".into(),
                            }
                        }
                    }
                    Err(e) => CommandResult::Err {
                        code: ErrorCode::InternalError,
                        message: e.to_string(),
                    },
                }
            }
            None => CommandResult::Err {
                code: ErrorCode::InvalidInput,
                message: format!("Failed to start RTMP receive for '{url}'"),
            },
        }
    }

    // ── Stream Library ─────────────────────────────────────

    pub fn cmd_add_stream_library_entry(
        &mut self,
        url: String,
        mode: crate::stream::SrtMode,
    ) -> CommandResult {
        if !self
            .external_io
            .stream_library
            .iter()
            .any(|(u, _)| u == &url)
        {
            self.external_io.stream_library.push((url, mode));
        }
        CommandResult::Ok
    }

    pub fn cmd_remove_stream_library_entry(&mut self, url: &str) -> CommandResult {
        self.external_io.stream_library.retain(|(u, _)| u != url);
        CommandResult::Ok
    }

    pub fn cmd_add_hls_library_entry(&mut self, url: String) -> CommandResult {
        if !self.external_io.hls_library.contains(&url) {
            log::info!("Added HLS source to library via API: {url}");
            self.external_io.hls_library.push(url);
        }
        CommandResult::Ok
    }

    pub fn cmd_remove_hls_library_entry(&mut self, url: &str) -> CommandResult {
        self.external_io.hls_library.retain(|u| u != url);
        CommandResult::Ok
    }

    pub fn cmd_add_dash_library_entry(&mut self, url: String) -> CommandResult {
        if !self.external_io.dash_library.contains(&url) {
            log::info!("Added DASH source to library via API: {url}");
            self.external_io.dash_library.push(url);
        }
        CommandResult::Ok
    }

    pub fn cmd_remove_dash_library_entry(&mut self, url: &str) -> CommandResult {
        self.external_io.dash_library.retain(|u| u != url);
        CommandResult::Ok
    }

    pub fn cmd_add_rtmp_library_entry(
        &mut self,
        url: String,
        mode: crate::stream::RtmpMode,
    ) -> CommandResult {
        if !self.external_io.rtmp_library.iter().any(|(u, _)| u == &url) {
            log::info!("Added RTMP source to library via API: {url} ({mode})");
            self.external_io.rtmp_library.push((url, mode));
        }
        CommandResult::Ok
    }

    pub fn cmd_remove_rtmp_library_entry(&mut self, url: &str) -> CommandResult {
        self.external_io.rtmp_library.retain(|(u, _)| u != url);
        CommandResult::Ok
    }

    pub fn cmd_add_html_library_entry(&mut self, url: String) -> CommandResult {
        if !self.external_io.html_library.contains(&url) {
            log::info!("Added HTML source to library: {url}");
            self.external_io.html_library.push(url);
        }
        CommandResult::Ok
    }

    pub fn cmd_remove_html_library_entry(&mut self, url: &str) -> CommandResult {
        self.external_io.html_library.retain(|u| u != url);
        CommandResult::Ok
    }

    /// Render-thread Syphon maintenance, called ~1×/sec (see `render_mixer_frame`).
    ///
    /// Two jobs, both removing the start/stop-ordering fragility that used to
    /// require coordinated launch and manual re-probes:
    ///   1. **Auto-rediscover** — re-scan `SyphonServerDirectory` so a producer
    ///      that starts, restarts, or republishes *after* Varda is noticed
    ///      without an external rescan poke. Keeps the snapshot/library list
    ///      fresh for the UI and any external controller's GET fallback.
    ///   2. **Late-bind pending decks** — any Syphon deck deferred at restore
    ///      time (`persistence::PendingSyphonDeck`) is attached the moment its
    ///      named server appears. No `black_hole` placeholder, no failed-restore.
    #[cfg(target_os = "macos")]
    pub fn reconcile_syphon(&mut self) {
        const SCAN_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);
        if self.external_io.last_syphon_scan.elapsed() < SCAN_INTERVAL {
            return;
        }
        self.external_io.last_syphon_scan = std::time::Instant::now();

        // (1) Re-scan. Cheap directory query; safe to run every tick-second.
        self.external_io.syphon_manager.discover();

        if self.external_io.pending_syphon.is_empty() {
            return;
        }

        // (2) Bind any pending deck whose server is now available.
        let available: std::collections::HashSet<String> = self
            .external_io
            .syphon_manager
            .sources()
            .iter()
            .map(|s| s.name.clone())
            .collect();

        // Pull the ready ones out; leave the rest pending for the next pass.
        let mut ready: Vec<crate::persistence::PendingSyphonDeck> = Vec::new();
        self.external_io
            .pending_syphon
            .retain(|p| match &p.config.source {
                crate::scene::SourceConfig::Syphon { name, .. } if available.contains(name) => {
                    ready.push(p.clone());
                    false
                }
                _ => true,
            });

        for p in ready {
            let crate::scene::SourceConfig::Syphon { name, .. } = &p.config.source else {
                continue;
            };
            let server_name = name.clone();
            let channel_uuid = p.channel_uuid.clone();
            match self.cmd_add_syphon_deck(&channel_uuid, &server_name) {
                CommandResult::Ok
                | CommandResult::OkWithId { .. }
                | CommandResult::OkWithData { .. } => {
                    // Restore the saved *identity* and the full saved
                    // configuration onto the deck we just bound, matched by
                    // name so an idempotent no-op does not mis-target.
                    //
                    // Identity matters as much as the properties: a persisted
                    // `BusInputRef::Deck(uuid)`, MIDI mapping or API caller
                    // addresses the deck this restores, and `cmd_add_syphon_deck`
                    // mints a fresh UUID. Without adopting the saved one the
                    // deck comes back but every reference to it stays dangling —
                    // a bus routed at it would hold black forever. Same
                    // principle as the structural scene merge: identity travels
                    // with the runtime it names.
                    let display_name = format!("🔗 {server_name}");
                    let mut bound = false;
                    let mut warnings = Vec::new();
                    if let Ok(ch_idx) = self.resolve_channel(&channel_uuid) {
                        if let Some(ch) = self.mixer.channel_mut(ch_idx) {
                            if let Some(slot) = ch
                                .decks
                                .iter_mut()
                                .find(|s| s.deck.source_name() == display_name)
                            {
                                slot.deck.set_uuid(p.config.uuid.clone());
                                Self::patch_deck_slot(
                                    slot,
                                    &p.config,
                                    &self.context,
                                    &self.registry,
                                    &mut warnings,
                                );
                                bound = true;
                            }
                        }
                    }
                    // What of its effects could not be put back, as the show
                    // said of the others when it was opened.
                    for warning in warnings {
                        self.session.notifications.warn(warning);
                    }
                    // The source it was waiting for now exists, so routes that
                    // named it can resolve again. Nothing else re-checks them.
                    if bound {
                        self.reconcile_buses();
                    }
                    log::info!("Syphon deck '{server_name}' late-bound to channel {channel_uuid}");
                }
                CommandResult::Err { code, message } => {
                    // A missing channel means the user deleted it after restore —
                    // there is nothing left to bind to, so drop the pending deck
                    // rather than retrying forever.
                    if code == ErrorCode::NotFound {
                        log::info!(
                            "Dropping Syphon late-bind for '{server_name}': channel {channel_uuid} no longer exists"
                        );
                        continue;
                    }
                    log::warn!(
                        "Syphon late-bind for '{server_name}' (channel {channel_uuid}) failed: {message}; will retry"
                    );
                    // Requeue to retry on the next reconcile.
                    self.external_io.pending_syphon.push(p);
                }
            }
        }
    }
}
