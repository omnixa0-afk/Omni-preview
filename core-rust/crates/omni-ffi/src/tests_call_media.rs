#[cfg(test)]
mod call_media_tests {
    //! The call conductor behind the C ABI: the core-lock rule, the free, the registry, leases and
    //! the JSON. The media module is a minimal fake here; the conductor's own behaviour is tested
    //! in omni-call-media.

    use std::collections::{HashMap, VecDeque};
    use std::ffi::{CStr, CString};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use omni_call_media::engine::{
        Bgra, BgraMut, CaptureId, DecodedFrame, EngineResult, HubId, MediaEngine, Nv12, Nv12Mut,
        PlaybackId, PlaybackStats, RouterId, SessionId, Sink, I420,
    };
    use omni_call_media::native::{AbrTarget, RouterRequests};
    use omni_call_media::{CallLink, CallSetup, StartOptions, Timings};
    use omni_types::{
        RealtimeMediaNegotiationSnapshot, RealtimeMediaNegotiationStatus, RealtimeMediaSelectionV1,
        RealtimeVideoCodec, RealtimeVideoPixelFormat, RealtimeVideoSelectionV1,
        RealtimeVideoStreamV1,
    };

    use crate::{
        call_media_calls, call_media_start_inner, omni_app_free, omni_app_init,
        omni_call_media_command, omni_call_media_group_receiver_lease_acquire,
        omni_call_media_lease_is_current, omni_call_media_lease_release,
        omni_call_media_receiver_drain_bgra, omni_call_media_receiver_lease_acquire,
        omni_call_media_sender_lease_acquire, omni_call_media_sender_push_bgra,
        omni_call_media_sender_push_i420, omni_call_media_sender_push_nv12,
        omni_call_media_snapshot, omni_call_media_stop, omni_call_media_wait_change,
        omni_identity_create_account, omni_string_free, packet_target, packet_targets, require_handle,
        CallMediaScript, OmniAppHandle, OMNI_CALL_MEDIA_BUFFER_TOO_SMALL,
        OMNI_CALL_MEDIA_INVALID_ARGUMENT, OMNI_CALL_MEDIA_OK, OMNI_CALL_MEDIA_RETIRED,
        OMNI_CALL_MEDIA_SKIPPED, OMNI_CALL_MEDIA_UNKNOWN_LEASE,
    };

    /// The module, as little as the conductor needs: objects with ids, live or destroyed, and the
    /// packet sink each session was given.
    #[derive(Default)]
    struct FakeState {
        next: usize,
        live: HashMap<usize, (&'static str, bool)>,
        sink_contexts: HashMap<usize, usize>,
        pushes: usize,
        /// The router saw the peer's video: the next request asks for a receiver.
        receiver_wanted: bool,
        /// Decoded frames a receiver drains, in order.
        frames: VecDeque<Vec<u8>>,
    }

    #[derive(Default)]
    struct FakeEngine {
        state: Mutex<FakeState>,
    }

    unsafe extern "C" fn fake_router_deliver(_: *mut std::ffi::c_void, _: *const u8, _: usize) {}

    impl FakeEngine {
        fn create(&self, kind: &'static str) -> usize {
            let mut state = self.state.lock().unwrap();
            state.next += 1;
            let id = state.next;
            state.live.insert(id, (kind, true));
            id
        }

        fn destroy(&self, id: usize) {
            if let Some(entry) = self.state.lock().unwrap().live.get_mut(&id) {
                entry.1 = false;
            }
        }

        fn live(&self, kind: &str) -> Vec<usize> {
            let mut live: Vec<usize> = self
                .state
                .lock()
                .unwrap()
                .live
                .iter()
                .filter(|(_, (k, live))| *k == kind && *live)
                .map(|(id, _)| *id)
                .collect();
            live.sort_unstable();
            live
        }

        fn is_live(&self, id: usize) -> bool {
            self.state
                .lock()
                .unwrap()
                .live
                .get(&id)
                .is_some_and(|(_, live)| *live)
        }

        fn sink_context(&self, id: usize) -> Option<usize> {
            self.state.lock().unwrap().sink_contexts.get(&id).copied()
        }

        fn set_sink(&self, id: usize, sink: Option<Sink>) -> EngineResult<()> {
            let mut state = self.state.lock().unwrap();
            match sink {
                Some(sink) => state.sink_contexts.insert(id, sink.context),
                None => state.sink_contexts.remove(&id),
            };
            Ok(())
        }
    }

    impl MediaEngine for FakeEngine {
        fn hub_create(&self) -> EngineResult<HubId> {
            Ok(HubId(self.create("hub")))
        }
        fn hub_destroy(&self, hub: HubId) {
            self.destroy(hub.0)
        }
        fn hub_set_network_up(&self, _: HubId, _: bool) -> EngineResult<()> {
            Ok(())
        }
        fn router_create(&self) -> EngineResult<RouterId> {
            Ok(RouterId(self.create("router")))
        }
        fn router_destroy(&self, router: RouterId) {
            self.destroy(router.0)
        }
        fn router_set_group_mode(&self, _: RouterId, _: bool) -> EngineResult<()> {
            Ok(())
        }
        fn router_set_call_hub(&self, _: RouterId, _: Option<HubId>) -> EngineResult<()> {
            Ok(())
        }
        fn router_set_sender(&self, _: RouterId, _: Option<SessionId>) -> EngineResult<()> {
            Ok(())
        }
        fn router_set_receiver(&self, _: RouterId, _: Option<SessionId>) -> EngineResult<()> {
            Ok(())
        }
        fn router_set_audio_capture(&self, _: RouterId, _: Option<CaptureId>) -> EngineResult<()> {
            Ok(())
        }
        fn router_set_audio_playback(&self, _: RouterId, _: Option<PlaybackId>) -> EngineResult<()> {
            Ok(())
        }
        fn router_set_group_sender(
            &self,
            _: RouterId,
            _: [u8; 8],
            _: Option<SessionId>,
            _: Option<PlaybackId>,
        ) -> EngineResult<()> {
            Ok(())
        }
        fn router_take_requests(&self, _: RouterId) -> EngineResult<RouterRequests> {
            let wanted = std::mem::take(&mut self.state.lock().unwrap().receiver_wanted);
            Ok(RouterRequests {
                video_receiver_wanted: i32::from(wanted),
                ..RouterRequests::default()
            })
        }
        fn router_inbound(&self, router: RouterId) -> Sink {
            Sink {
                sink: fake_router_deliver,
                context: router.0,
            }
        }
        fn session_create(&self, _: HubId, _: &str) -> EngineResult<SessionId> {
            Ok(SessionId(self.create("session")))
        }
        fn session_destroy(&self, session: SessionId) {
            self.destroy(session.0)
        }
        fn session_set_packet_sink(&self, session: SessionId, sink: Option<Sink>) -> EngineResult<()> {
            self.set_sink(session.0, sink)
        }
        fn session_request_keyframe(&self, _: SessionId) -> EngineResult<()> {
            Ok(())
        }
        fn session_set_max_bitrate(&self, _: SessionId, _: i32) -> EngineResult<()> {
            Ok(())
        }
        fn session_update_abr(&self, _: SessionId) -> EngineResult<AbrTarget> {
            Ok(AbrTarget::default())
        }
        fn session_transport_rtt_us(&self, _: SessionId) -> EngineResult<i64> {
            Ok(-1)
        }
        fn session_diagnostics_json(&self, _: SessionId) -> EngineResult<String> {
            Ok("{}".to_string())
        }
        fn session_push_nv12(&self, _: SessionId, _: Nv12<'_>, _: bool) -> EngineResult<()> {
            self.state.lock().unwrap().pushes += 1;
            Ok(())
        }
        fn session_push_bgra(&self, _: SessionId, _: Bgra<'_>, _: bool) -> EngineResult<()> {
            self.state.lock().unwrap().pushes += 1;
            Ok(())
        }
        fn session_push_i420(&self, _: SessionId, _: I420<'_>, _: bool) -> EngineResult<()> {
            self.state.lock().unwrap().pushes += 1;
            Ok(())
        }
        fn session_drain_bgra(&self, _: SessionId, buffer: &mut Vec<u8>) -> EngineResult<Option<DecodedFrame>> {
            let Some(frame) = self.state.lock().unwrap().frames.pop_front() else {
                return Ok(None);
            };
            buffer.clear();
            buffer.extend_from_slice(&frame);
            Ok(Some(DecodedFrame {
                width: 2,
                height: 2,
                rtp_timestamp: 7,
                timestamp_us: 9,
            }))
        }
        fn capture_create(&self, _: HubId, _: &str) -> EngineResult<CaptureId> {
            Ok(CaptureId(self.create("capture")))
        }
        fn capture_destroy(&self, capture: CaptureId) {
            self.destroy(capture.0)
        }
        fn capture_set_packet_sink(&self, capture: CaptureId, sink: Option<Sink>) -> EngineResult<()> {
            self.set_sink(capture.0, sink)
        }
        fn capture_set_muted(&self, _: CaptureId, _: bool) -> EngineResult<()> {
            Ok(())
        }
        fn capture_level(&self, _: CaptureId) -> EngineResult<f32> {
            Ok(0.0)
        }
        fn capture_digital_silence_ms(&self, _: CaptureId) -> EngineResult<i64> {
            Ok(0)
        }
        fn capture_diagnostics(&self, _: CaptureId) -> EngineResult<String> {
            Ok(String::new())
        }
        fn capture_packets_sent(&self, _: CaptureId) -> EngineResult<u64> {
            Ok(0)
        }
        fn playback_create(&self, _: Option<HubId>, _: &str) -> EngineResult<PlaybackId> {
            Ok(PlaybackId(self.create("playback")))
        }
        fn playback_destroy(&self, playback: PlaybackId) {
            self.destroy(playback.0)
        }
        fn playback_set_packet_sink(&self, playback: PlaybackId, sink: Option<Sink>) -> EngineResult<()> {
            self.set_sink(playback.0, sink)
        }
        fn playback_level(&self, _: PlaybackId) -> EngineResult<f32> {
            Ok(0.0)
        }
        fn playback_set_volume(&self, _: PlaybackId, _: f32) -> EngineResult<()> {
            Ok(())
        }
        fn playback_set_share_volume(&self, _: PlaybackId, _: f32) -> EngineResult<()> {
            Ok(())
        }
        fn playback_share_sound(&self, _: PlaybackId) -> EngineResult<(bool, f32)> {
            Ok((false, 0.0))
        }
        fn playback_stats(&self, _: PlaybackId) -> EngineResult<PlaybackStats> {
            Ok(PlaybackStats::default())
        }
        fn scale_bgra(&self, _: Bgra<'_>, _: BgraMut<'_>) -> EngineResult<()> {
            Ok(())
        }
        fn scale_nv12(&self, _: Nv12<'_>, _: Nv12Mut<'_>) -> EngineResult<()> {
            Ok(())
        }
    }

    /// Unique across the tests running in parallel: the clock alone repeats within its resolution,
    /// and two cores on one folder refuse each other.
    fn unique_suffix() -> String {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        omni_storage::sweep_stale_test_temp();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time should be after unix epoch")
            .as_nanos();
        format!("{nanos}-{}", NEXT.fetch_add(1, Ordering::Relaxed))
    }

    fn new_core() -> *mut OmniAppHandle {
        let db_path = std::env::temp_dir()
            .join("omni-call-media-ffi-tests")
            .join(unique_suffix())
            .join("omni.db");
        let config = CString::new(format!(
            r#"{{"db_path":"{}"}}"#,
            db_path.to_string_lossy().replace('\\', "\\\\")
        ))
        .unwrap();
        let handle = omni_app_init(config.as_ptr());
        assert!(!handle.is_null());
        let account = CString::new(r#"{"display_name":"Call Media","device_label":"Call Media Device"}"#).unwrap();
        omni_string_free(omni_identity_create_account(handle, account.as_ptr()));
        handle
    }

    fn app_id(handle: *mut OmniAppHandle) -> u64 {
        crate::call_media_app_id(handle).expect("a live core")
    }

    /// A 1:1 dialog with an approved contact, by the shell's own path: a contact added by hand is
    /// approved, and the dialog is linked to it.
    fn approved_dialog(handle: *mut OmniAppHandle, name: &str) -> String {
        let suffix = unique_suffix();
        let dialog = omni_types::dialog_key_from_instance_id(&format!("call-media-{name}-{suffix}"));
        let core = require_handle(handle).expect("live core");
        let contact = core
            .inner
            .add_contact(&omni_identity::AddContactInput {
                petname: format!("Peer {name}"),
                remote_account_id: Some(omni_identity::AccountId(format!("acct-call-media-{name}-{suffix}"))),
                public_display_name: Some(format!("Peer {name}")),
                remote_instance_id: None,
                primary_dialog_key: None,
                initial_observation: None,
            })
            .expect("contact added");
        core.inner
            .attach_dialog_to_contact(&contact.contact_id, dialog.clone())
            .expect("dialog linked to the approved contact");
        dialog
    }

    fn waiting(dialog: &str) -> RealtimeMediaNegotiationSnapshot {
        RealtimeMediaNegotiationSnapshot {
            dialog_key: dialog.to_string(),
            status: RealtimeMediaNegotiationStatus::WaitingForRemoteCapabilities,
            local_capabilities: None,
            remote_capabilities: None,
            selected: None,
            send_video: None,
            receive_video: None,
            diagnostic: None,
            updated_at_unix_ms: 1,
        }
    }

    /// Negotiated, with video we send (so a sender session is built) and none we receive.
    fn sending_video(dialog: &str) -> RealtimeMediaNegotiationSnapshot {
        let stream = RealtimeVideoStreamV1 {
            sender_capabilities_id: "caps".to_string(),
            codec: RealtimeVideoCodec::H264,
            payload_type: 96,
            width: 1280,
            height: 720,
            fps: 30,
            target_bitrate_bps: 1_500_000,
            reason: String::new(),
        };
        RealtimeMediaNegotiationSnapshot {
            status: RealtimeMediaNegotiationStatus::Negotiated,
            selected: Some(RealtimeMediaSelectionV1 {
                dialog_key: dialog.to_string(),
                session_id: "session".to_string(),
                max_datagram_bytes: 1000,
                video: Some(RealtimeVideoSelectionV1 {
                    streams: vec![stream.clone()],
                    capture_pixel_format: RealtimeVideoPixelFormat::Nv12,
                    rtcp_feedback_enabled: true,
                }),
                selected_at_unix_ms: 1,
            }),
            send_video: Some(stream),
            ..waiting(dialog)
        }
    }

    /// Negotiated both ways: a sender and, once the peer's video arrives, a receiver.
    fn video_both_ways(dialog: &str) -> RealtimeMediaNegotiationSnapshot {
        let mut negotiation = sending_video(dialog);
        negotiation.receive_video = negotiation.send_video.clone();
        negotiation
    }

    struct Call {
        engine: Arc<FakeEngine>,
        script: CallMediaScript,
        dialog: String,
    }

    fn start_call(handle: *mut OmniAppHandle, dialog: &str, negotiation: RealtimeMediaNegotiationSnapshot) -> Call {
        start_call_with(handle, dialog, CallMediaScript::new(negotiation))
    }

    fn test_options() -> StartOptions {
        let mut options = StartOptions::default();
        options.timings = Timings {
            retire_gate_ms: 300,
            ..Timings::default()
        };
        options
    }

    fn try_start(
        handle: *mut OmniAppHandle,
        dialog: &str,
        script: CallMediaScript,
        engine: Arc<FakeEngine>,
    ) -> omni_types::OmniResult<crate::CallMediaStartedDto> {
        let as_engine: Arc<dyn MediaEngine> = engine;
        call_media_start_inner(
            handle,
            CallSetup {
                dialog_key: dialog.to_string(),
                ..CallSetup::default()
            },
            move || Ok((as_engine, None)),
            test_options(),
            Some(script),
        )
    }

    fn try_start_group(
        handle: *mut OmniAppHandle,
        dialog: &str,
    ) -> omni_types::OmniResult<crate::CallMediaStartedDto> {
        call_media_start_inner(
            handle,
            CallSetup {
                dialog_key: dialog.to_string(),
                group: true,
                ..CallSetup::default()
            },
            || Ok((Arc::new(FakeEngine::default()) as Arc<dyn MediaEngine>, None)),
            test_options(),
            Some(CallMediaScript::new(waiting(dialog))),
        )
    }

    fn start_call_with(handle: *mut OmniAppHandle, dialog: &str, script: CallMediaScript) -> Call {
        let engine = Arc::new(FakeEngine::default());
        let started = try_start(handle, dialog, script.clone(), engine.clone())
            .expect("the call's media starts");
        assert!(!started.already_running);
        Call {
            engine,
            script,
            dialog: dialog.to_string(),
        }
    }

    fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// The sender session, once the conductor built it.
    fn wait_for_sender(call: &Call) -> usize {
        wait_until("the sender session", || !call.engine.live("session").is_empty());
        call.engine.live("session")[0]
    }

    fn take_payload(payload: *mut std::os::raw::c_char) -> serde_json::Value {
        assert!(!payload.is_null());
        let text = unsafe { CStr::from_ptr(payload) }.to_string_lossy().into_owned();
        omni_string_free(payload);
        serde_json::from_str(&text).expect("payload json")
    }

    fn command(handle: *mut OmniAppHandle, json: &str) -> serde_json::Value {
        let json = CString::new(json).unwrap();
        take_payload(omni_call_media_command(handle, json.as_ptr()))
    }

    fn snapshot(handle: *mut OmniAppHandle) -> serde_json::Value {
        take_payload(omni_call_media_snapshot(handle))
    }

    fn link_of(handle: *mut OmniAppHandle) -> Arc<crate::FfiCallLink> {
        call_media_calls()
            .get(&app_id(handle))
            .expect("a running call")
            .link
            .clone()
    }

    /// Run `call` on a thread and wait for it a bounded time: a deadlock fails the test instead
    /// of hanging it.
    fn bounded<T: Send + 'static>(what: &str, call: impl FnOnce() -> T + Send + 'static) -> T {
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = done_tx.send(call());
        });
        done_rx
            .recv_timeout(Duration::from_secs(15))
            .unwrap_or_else(|_| panic!("{what} did not return: deadlock"))
    }

    #[test]
    fn stop_while_the_conductor_waits_for_the_core_lock_held_by_another_call_does_not_deadlock() {
        let handle = new_core();
        let call = start_call(handle, &approved_dialog(handle, "lock"), waiting("lock"));
        // The peer never answers: the conductor keeps asking the core (publish, then polls).
        wait_until("the first core call", || call.script.entering_core.load(Ordering::SeqCst) > 0);

        let address = handle as usize;
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            // An unrelated call holding the core's lock.
            let core = require_handle(address as *mut OmniAppHandle).expect("live");
            held_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            let _ = core.inner.ping();
        });
        held_rx.recv().unwrap();
        // The conductor is now inside a link call, waiting for that lock.
        let entered = call.script.entering_core.load(Ordering::SeqCst);
        wait_until("a link call waiting for the core lock", || {
            call.script.entering_core.load(Ordering::SeqCst) > entered
        });

        let (stopped_tx, stopped_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let payload = omni_call_media_stop(address as *mut OmniAppHandle);
            let _ = stopped_tx.send(take_payload(payload));
        });
        std::thread::sleep(Duration::from_millis(200));
        // The unrelated call finishes; the conductor's link call gets the lock and returns, its
        // loop sees the stop, and the stop completes.
        release_tx.send(()).unwrap();
        holder.join().unwrap();
        let stopped = stopped_rx
            .recv_timeout(Duration::from_secs(15))
            .expect("the stop returns once the unrelated call let the core go");
        assert_eq!(stopped["stopped"], true);
        assert!(call.engine.live("router").is_empty(), "the router went with the call");
        assert!(call.engine.live("hub").is_empty());
        omni_app_free(handle);
    }

    #[test]
    fn freeing_the_core_with_a_running_call_stops_the_conductor_first_and_later_link_calls_find_no_core() {
        let handle = new_core();
        let call = start_call(handle, &approved_dialog(handle, "free"), sending_video("free"));
        wait_for_sender(&call);
        let link = link_of(handle);
        let target = link.target_id;
        assert!(packet_target(target).is_some());
        let app = app_id(handle);

        let address = handle as usize;
        bounded("omni_app_free", move || omni_app_free(address as *mut OmniAppHandle));

        assert!(call_media_calls().get(&app).is_none(), "the call left the registry");
        assert!(call.engine.live("router").is_empty());
        assert!(call.engine.live("hub").is_empty());
        assert!(call.engine.live("session").is_empty(), "no lease held: the sender is gone");
        assert!(packet_target(target).is_none(), "the call's packet target is gone");
        let error = link.negotiation().expect_err("no core behind the link");
        assert!(error.starts_with("core gone"), "{error}");
        // No crash on the rest either.
        link.clear_negotiation();
        assert_eq!(link.path_answering(), None);
        // The engine's late packet by the old context reaches nothing.
        crate::omni_realtime_media_packet_sink(target as usize as *mut std::ffi::c_void, [1u8; 4].as_ptr(), 4);
        // The exports with the freed handle answer, not crash.
        let stopped = take_payload(omni_call_media_stop(handle));
        assert_eq!(stopped["ok"], false);
    }

    #[test]
    fn starting_the_same_dialog_again_keeps_the_call_and_another_dialog_replaces_it() {
        let handle = new_core();
        let first_dialog = approved_dialog(handle, "twice");
        let first = start_call(handle, &first_dialog, waiting(&first_dialog));
        let first_target = link_of(handle).target_id;
        let first_router = first.engine.live("router");
        assert_eq!(first_router.len(), 1);

        let again = call_media_start_inner(
            handle,
            CallSetup {
                dialog_key: first_dialog.clone(),
                ..CallSetup::default()
            },
            || -> Result<(Arc<dyn MediaEngine>, _), String> { panic!("no new engine for the same dialog") },
            StartOptions::default(),
            None,
        )
        .expect("the same dialog again");
        assert!(again.already_running);
        assert_eq!(link_of(handle).target_id, first_target, "the same call runs");
        assert!(first.engine.is_live(first_router[0]));

        let second_dialog = approved_dialog(handle, "other");
        let engine = Arc::new(FakeEngine::default());
        let as_engine: Arc<dyn MediaEngine> = engine.clone();
        let replaced = call_media_start_inner(
            handle,
            CallSetup {
                dialog_key: second_dialog.clone(),
                ..CallSetup::default()
            },
            move || Ok((as_engine, None)),
            StartOptions::default(),
            Some(CallMediaScript::new(waiting(&second_dialog))),
        )
        .expect("another dialog");
        assert!(replaced.replaced && !replaced.already_running);
        assert!(!first.engine.is_live(first_router[0]), "the old call was stopped first");
        assert!(packet_target(first_target).is_none());
        assert_eq!(link_of(handle).dialog_key, second_dialog);
        assert_eq!(engine.live("router").len(), 1);
        omni_app_free(handle);
    }

    #[test]
    fn a_lease_taken_before_stop_answers_retired_and_its_release_frees_the_session() {
        let handle = new_core();
        let call = start_call(handle, &approved_dialog(handle, "lease"), sending_video("lease"));
        let sender = wait_for_sender(&call);
        let lease = omni_call_media_sender_lease_acquire(handle);
        assert_ne!(lease, 0, "a sender to push into");
        assert_eq!(omni_call_media_lease_is_current(lease), 1);

        assert_eq!(take_payload(omni_call_media_stop(handle))["stopped"], true);
        assert!(call.engine.is_live(sender), "the lease still holds the session");
        assert_eq!(omni_call_media_lease_is_current(lease), 0);
        let y = [0u8; 16 * 16];
        let uv = [0u8; 16 * 8];
        let pushed = omni_call_media_sender_push_nv12(
            lease,
            y.as_ptr(),
            16,
            uv.as_ptr(),
            16,
            16,
            16,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        );
        assert_eq!(pushed, OMNI_CALL_MEDIA_RETIRED);
        // A receiver call on a sender lease is not a crash either.
        let mut len = 0usize;
        let drained = omni_call_media_receiver_drain_bgra(
            lease,
            std::ptr::null_mut(),
            0,
            &mut len,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        );
        assert_eq!(drained, OMNI_CALL_MEDIA_UNKNOWN_LEASE);
        assert_eq!(omni_call_media_sender_lease_acquire(handle), 0, "no call, no lease");

        omni_call_media_lease_release(lease);
        wait_until("the sender's destroy", || !call.engine.is_live(sender));
        assert_eq!(omni_call_media_lease_is_current(lease), -1);
        assert_eq!(
            omni_call_media_sender_push_nv12(
                lease,
                y.as_ptr(),
                16,
                uv.as_ptr(),
                16,
                16,
                16,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            ),
            OMNI_CALL_MEDIA_UNKNOWN_LEASE
        );
        omni_app_free(handle);
    }

    #[test]
    fn stop_removes_the_packet_target_and_unwires_the_inbound_sink() {
        let handle = new_core();
        let call = start_call(handle, &approved_dialog(handle, "unwire"), sending_video("unwire"));
        let sender = wait_for_sender(&call);
        let target = link_of(handle).target_id;
        let inbound = require_handle(handle).unwrap().inner.realtime_media_inbound_handle();
        assert!(inbound.is_wired(&call.dialog), "the router receives the call's datagrams");
        assert!(packet_target(target).is_some());
        assert_eq!(
            call.engine.sink_context(sender),
            Some(target as usize),
            "the session's sink context is the target's id, not a pointer"
        );

        assert_eq!(take_payload(omni_call_media_stop(handle))["stopped"], true);
        assert!(!inbound.is_wired(&call.dialog));
        assert!(packet_target(target).is_none());
        assert_eq!(take_payload(omni_call_media_stop(handle))["stopped"], false, "nothing left to stop");
        omni_app_free(handle);
    }

    #[test]
    fn snapshot_and_commands_round_trip_as_json() {
        let handle = new_core();
        assert_eq!(snapshot(handle), serde_json::Value::Null, "no call, no snapshot");
        assert_eq!(command(handle, r#"{"command":"set_muted","muted":true}"#)["ok"], false);

        let dialog = approved_dialog(handle, "json");
        let call = start_call(handle, &dialog, sending_video(&dialog));
        wait_for_sender(&call);
        let first = snapshot(handle);
        assert_eq!(first["dialog_key"], serde_json::Value::String(dialog.clone()));
        assert_eq!(first["running"], true);
        assert_eq!(first["muted"], false);
        assert_eq!(first["wanted_video_source"], serde_json::Value::Null);

        assert_eq!(command(handle, r#"{"command":"set_muted","muted":true}"#), serde_json::Value::Null);
        wait_until("muted in the snapshot", || snapshot(handle)["muted"] == true);

        assert_eq!(command(handle, r#"{"command":"want_video","want":"camera"}"#), serde_json::Value::Null);
        wait_until("a camera wanted", || snapshot(handle)["wanted_video_source"]["kind"] == "camera");
        let wanted = snapshot(handle)["wanted_video_source"].clone();
        assert_eq!(wanted["pixel_format"], "nv12");
        let generation = wanted["generation"].as_u64().unwrap();
        assert_eq!(
            command(
                handle,
                &format!(r#"{{"command":"video_source_started","generation":{generation},"declared_fps":30}}"#)
            ),
            serde_json::Value::Null
        );
        wait_until("the camera active", || snapshot(handle)["local_video_active"] == true);
        let change = snapshot(handle)["change"].as_u64().unwrap();
        assert!(change > first["change"].as_u64().unwrap());

        for ok in [
            r#"{"command":"update_platform_facts","facts":{"can_share_screen":true,"cpu_load":"low","camera_formats":[{"width":1280,"height":720,"fps":30,"pixel_format":"nv12"}]}}"#,
            r#"{"command":"update_preferences","preferences":{"codec":"h264","frame_rate":"fps30","bitrate":"economy"}}"#,
            r#"{"command":"want_video","want":"screen","source":{"width":1920,"height":1080}}"#,
            r#"{"command":"set_screen_share_resolution","width":1280,"height":720}"#,
            r#"{"command":"want_video","want":"stop_screen_share"}"#,
            r#"{"command":"video_source_failed","generation":999,"reason":"busy"}"#,
        ] {
            assert_eq!(command(handle, ok), serde_json::Value::Null, "{ok}");
        }
        for bad in [
            r#"{"command":"no_such_command"}"#,
            r#"{"command":"want_video","want":"sideways"}"#,
            r#"{"command":"want_video","want":"screen"}"#,
            r#"{"command":"update_preferences","preferences":{"codec":"vp8"}}"#,
            r#"{"command":"update_preferences","preferences":{"resolution":{"width":7680,"height":4320},"frame_rate":"fps60"}}"#,
        ] {
            assert_eq!(command(handle, bad)["ok"], false, "{bad}");
        }

        // A change wakes a waiter; with nothing changing, the wait times out at the current change.
        let seen = snapshot(handle)["change"].as_u64().unwrap();
        let address = handle as usize;
        let waiter = std::thread::spawn(move || {
            crate::omni_call_media_wait_change(address as *mut OmniAppHandle, seen, 10_000)
        });
        std::thread::sleep(Duration::from_millis(50));
        command(handle, r#"{"command":"set_muted","muted":false}"#);
        assert!(waiter.join().unwrap() > seen);

        assert_eq!(take_payload(omni_call_media_stop(handle))["stopped"], true);
        assert_eq!(crate::omni_call_media_wait_change(handle, 0, 10_000), 0, "no call: at once");
        omni_app_free(handle);
    }

    // ---- Review round: lifecycle, refusals, races, planes --------------------------------------

    fn assert_wired(handle: *mut OmniAppHandle, dialog: &str, wired: bool) {
        let inbound = require_handle(handle).unwrap().inner.realtime_media_inbound_handle();
        assert_eq!(inbound.is_wired(dialog), wired, "inbound sink wired for {dialog}");
    }

    #[test]
    fn a_stop_and_a_start_of_one_dialog_do_not_overlap_and_the_new_call_keeps_its_inbound_sink() {
        let handle = new_core();
        let dialog = approved_dialog(handle, "overlap");
        let old = start_call(handle, &dialog, waiting(&dialog));
        // The old call's unwire comes late: its stop is still inside it when the new start comes.
        old.script.unwire_delay_ms.store(400, Ordering::SeqCst);
        let address = handle as usize;
        let stopper = std::thread::spawn(move || take_payload(omni_call_media_stop(address as *mut OmniAppHandle)));
        std::thread::sleep(Duration::from_millis(100));
        let engine = Arc::new(FakeEngine::default());
        let old_engine = old.engine.clone();
        let (started, old_routers_at_start) = bounded("the start", {
            let dialog = dialog.clone();
            let engine = engine.clone();
            move || {
                let started = try_start(address as *mut OmniAppHandle, &dialog, CallMediaScript::new(waiting(&dialog)), engine)
                    .map(|s| (s.already_running, s.replaced));
                (started, old_engine.live("router").len())
            }
        });
        let started = started.expect("the new call starts after the stop");
        assert_eq!(old_routers_at_start, 0, "the start waited for the old call's whole teardown");
        assert_eq!(started, (false, false), "the stop had finished: nothing to replace");
        assert_eq!(stopper.join().unwrap()["stopped"], true);
        assert!(old.engine.live("router").is_empty());
        assert_eq!(engine.live("router").len(), 1);
        assert_wired(handle, &dialog, true);
        omni_app_free(handle);
    }

    #[test]
    fn two_concurrent_starts_of_one_dialog_leave_one_call_with_its_sink() {
        let handle = new_core();
        let dialog = approved_dialog(handle, "two-starts");
        let address = handle as usize;
        let engines: Vec<Arc<FakeEngine>> = (0..2).map(|_| Arc::new(FakeEngine::default())).collect();
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let starts: Vec<_> = engines
            .iter()
            .cloned()
            .map(|engine| {
                let (dialog, barrier) = (dialog.clone(), barrier.clone());
                std::thread::spawn(move || {
                    barrier.wait();
                    try_start(address as *mut OmniAppHandle, &dialog, CallMediaScript::new(waiting(&dialog)), engine)
                        .expect("a start")
                        .already_running
                })
            })
            .collect();
        let already: Vec<bool> = starts.into_iter().map(|start| start.join().unwrap()).collect();
        assert_eq!(already.iter().filter(|already| **already).count(), 1, "the second start found the first running: {already:?}");
        let routers: usize = engines.iter().map(|engine| engine.live("router").len()).sum();
        assert_eq!(routers, 1, "one call per profile");
        assert_wired(handle, &dialog, true);
        omni_app_free(handle);
    }

    #[test]
    fn a_late_unwire_of_an_old_link_leaves_a_newer_sink_of_the_same_dialog() {
        let handle = new_core();
        let dialog = approved_dialog(handle, "owner");
        let link = |target_id: u64| {
            let core = require_handle(handle).unwrap();
            crate::FfiCallLink {
                handle: handle as usize,
                dialog_key: dialog.clone(),
                target_id,
                feedback_targets: Default::default(),
                app_id: app_id(handle),
                sender: core.inner.realtime_media_sender(&dialog).unwrap(),
                inbound: core.inner.realtime_media_inbound_handle(),
                wired: Mutex::new(None),
                script: None,
            }
        };
        unsafe extern "C" fn ignore(_: *mut std::ffi::c_void, _: *const u8, _: usize) {}
        let sink = Sink { sink: ignore, context: 1 };
        let (old, new) = (link(u64::MAX - 1), link(u64::MAX - 2));
        old.wire_inbound(sink).unwrap();
        new.wire_inbound(sink).unwrap();
        old.unwire_inbound();
        assert_wired(handle, &dialog, true);
        new.unwire_inbound();
        assert_wired(handle, &dialog, false);
        omni_app_free(handle);
    }

    #[test]
    fn a_group_feedback_key_is_no_call() {
        let handle = new_core();
        for dialog in ["group:", " GROUP:abc", "group:abc#fb:0011223344556677"] {
            let error = try_start(handle, dialog, CallMediaScript::new(waiting(dialog)), Arc::new(FakeEngine::default()))
                .err()
                .expect("refused");
            assert!(error.to_string().contains("group"), "{dialog}: {error}");
        }
        assert!(call_media_calls().get(&app_id(handle)).is_none());
        omni_app_free(handle);
    }

    #[test]
    fn a_group_senders_feedback_has_a_target_of_its_own_until_the_call_ends() {
        use omni_call_media::CallLink;

        let handle = new_core();
        let dialog = "group:abc";
        try_start_group(handle, dialog).expect("a group call starts");
        let link = link_of(handle);
        let first = link.group_feedback_sink([1; 8]).expect("a target").context as u64;
        let again = link.group_feedback_sink([1; 8]).unwrap().context as u64;
        let other = link.group_feedback_sink([2; 8]).unwrap().context as u64;
        assert_eq!(first, again);
        assert_ne!(first, other);
        assert_ne!(first, link.target_id);
        assert!(packet_targets().read().contains_key(&first));
        assert_eq!(omni_call_media_group_receiver_lease_acquire(handle, c"0101010101010101".as_ptr()), 0);
        assert_eq!(omni_call_media_group_receiver_lease_acquire(handle, c"zz".as_ptr()), 0);
        assert_eq!(omni_call_media_group_receiver_lease_acquire(handle, std::ptr::null()), 0);
        crate::call_media_stop_impl(handle).expect("stops");
        for target in [first, other, link.target_id] {
            assert!(!packet_targets().read().contains_key(&target), "a target outlived its call");
        }
        omni_app_free(handle);
    }

    #[test]
    fn a_start_that_fails_leaves_the_running_call_alone() {
        let handle = new_core();
        let dialog = approved_dialog(handle, "keep");
        let call = start_call(handle, &dialog, waiting(&dialog));
        // No module.
        let failed = call_media_start_inner(
            handle,
            CallSetup { dialog_key: approved_dialog(handle, "nomodule"), ..CallSetup::default() },
            || -> Result<(Arc<dyn MediaEngine>, _), String> { Err("module not found".to_string()) },
            test_options(),
            None,
        );
        assert!(failed.is_err());
        // No route: a dialog without an approved contact.
        let stranger = omni_types::dialog_key_from_instance_id("call-media-stranger");
        assert!(try_start(handle, &stranger, CallMediaScript::new(waiting(&stranger)), Arc::new(FakeEngine::default())).is_err());
        assert_eq!(link_of(handle).dialog_key, dialog, "the running call is still the registered one");
        assert_eq!(call.engine.live("router").len(), 1, "and it was never stopped");
        assert_wired(handle, &dialog, true);
        omni_app_free(handle);
    }

    #[test]
    fn a_lease_made_while_the_core_is_freed_is_dropped_not_registered() {
        let handle = new_core();
        let dialog = approved_dialog(handle, "lease-free");
        let call = start_call(handle, &dialog, sending_video(&dialog));
        let sender = wait_for_sender(&call);
        let app = app_id(handle);
        // What an acquire on another thread holds when the free runs.
        let conductor = call_media_calls().get(&app).unwrap().conductor.clone();
        let lease = conductor.sender_lease().expect("a sender");
        drop(conductor);
        let address = handle as usize;
        bounded("omni_app_free", move || omni_app_free(address as *mut OmniAppHandle));
        assert!(call.engine.is_live(sender), "the lease in hand holds the session");
        let id = crate::call_media_register_lease(handle, app, None, crate::CallMediaLease::Sender(lease));
        assert_eq!(id, 0, "a freed core hands out no lease");
        wait_until("the sender's destroy", || !call.engine.is_live(sender));
    }

    #[test]
    fn freeing_the_core_while_the_conductor_waits_for_the_core_lock_does_not_deadlock() {
        let handle = new_core();
        let dialog = approved_dialog(handle, "free-lock");
        let call = start_call(handle, &dialog, waiting(&dialog));
        let app = app_id(handle);
        wait_until("the first core call", || call.script.entering_core.load(Ordering::SeqCst) > 0);
        let address = handle as usize;
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            let core = require_handle(address as *mut OmniAppHandle).expect("live");
            held_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            let _ = core.inner.ping();
        });
        held_rx.recv().unwrap();
        let entered = call.script.entering_core.load(Ordering::SeqCst);
        wait_until("a link call waiting for the core lock", || {
            call.script.entering_core.load(Ordering::SeqCst) > entered
        });
        let (freed_tx, freed_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            omni_app_free(address as *mut OmniAppHandle);
            let _ = freed_tx.send(());
        });
        std::thread::sleep(Duration::from_millis(200));
        release_tx.send(()).unwrap();
        holder.join().unwrap();
        freed_rx
            .recv_timeout(Duration::from_secs(15))
            .expect("the free returns once the unrelated call let the core go");
        assert!(call.engine.live("router").is_empty());
        assert!(call_media_calls().get(&app).is_none(), "the call left the registry");
    }

    #[test]
    fn a_start_racing_the_free_stops_its_own_conductor_and_reports_the_core_gone() {
        let handle = new_core();
        let dialog = approved_dialog(handle, "start-free");
        let address = handle as usize;
        let free_done = Arc::new(Mutex::new(None::<std::thread::JoinHandle<()>>));
        let mut script = CallMediaScript::new(waiting(&dialog));
        let slot = free_done.clone();
        // The free comes while the start is inside `Conductor::start` (after the route, before
        // registering): it retires the handle, then waits for the start to let the app go.
        script.on_wire = Some(Arc::new(move || {
            let free = std::thread::spawn(move || omni_app_free(address as *mut OmniAppHandle));
            let deadline = Instant::now() + Duration::from_secs(10);
            while crate::handle_is_live(address as *mut OmniAppHandle) {
                assert!(Instant::now() < deadline, "the free retires the handle");
                std::thread::sleep(Duration::from_millis(1));
            }
            *slot.lock().unwrap() = Some(free);
        }));
        let engine = Arc::new(FakeEngine::default());
        let started = bounded("the start", {
            let (dialog, engine) = (dialog.clone(), engine.clone());
            move || try_start(address as *mut OmniAppHandle, &dialog, script, engine).map(|_| ())
        });
        assert!(started.is_err(), "the core went during the start");
        let free = free_done.lock().unwrap().take().expect("the free ran");
        bounded("omni_app_free", move || free.join().unwrap());
        assert!(engine.live("router").is_empty(), "the start stopped its own call");
        assert!(engine.live("hub").is_empty());
    }

    /// A camera wanted and started, so frames are taken.
    fn camera_running(handle: *mut OmniAppHandle) {
        command(handle, r#"{"command":"want_video","want":"camera"}"#);
        wait_until("a camera wanted", || snapshot(handle)["wanted_video_source"]["kind"] == "camera");
        let generation = snapshot(handle)["wanted_video_source"]["generation"].as_u64().unwrap();
        command(
            handle,
            &format!(r#"{{"command":"video_source_started","generation":{generation},"declared_fps":30}}"#),
        );
        wait_until("the camera active", || snapshot(handle)["local_video_active"] == true);
    }

    #[test]
    fn pushes_check_their_planes_and_bgra_and_i420_frames_reach_the_sender() {
        let handle = new_core();
        let dialog = approved_dialog(handle, "planes");
        let call = start_call(handle, &dialog, sending_video(&dialog));
        wait_for_sender(&call);
        camera_running(handle);
        let lease = omni_call_media_sender_lease_acquire(handle);
        assert_ne!(lease, 0);
        let null = std::ptr::null_mut();
        let y = [0u8; 16 * 16];
        let uv = [0u8; 16 * 8];
        let nv12 = |y: *const u8, y_stride: i32, uv: *const u8, height: i32| {
            omni_call_media_sender_push_nv12(lease, y, y_stride, uv, 16, 16, height, null, null)
        };
        assert_eq!(nv12(y.as_ptr(), -16, uv.as_ptr(), 16), OMNI_CALL_MEDIA_INVALID_ARGUMENT, "negative stride");
        assert_eq!(nv12(y.as_ptr(), 8, uv.as_ptr(), 16), OMNI_CALL_MEDIA_INVALID_ARGUMENT, "stride below the width");
        assert_eq!(nv12(std::ptr::null(), 16, uv.as_ptr(), 16), OMNI_CALL_MEDIA_INVALID_ARGUMENT, "null plane");
        assert_eq!(nv12(y.as_ptr(), 16, std::ptr::null(), 16), OMNI_CALL_MEDIA_INVALID_ARGUMENT, "null chroma");
        assert_eq!(nv12(y.as_ptr(), 16, uv.as_ptr(), 0), OMNI_CALL_MEDIA_INVALID_ARGUMENT, "zero height");
        assert_eq!(
            omni_call_media_sender_push_bgra(lease, std::ptr::null(), 64, 16, 16, null, null),
            OMNI_CALL_MEDIA_INVALID_ARGUMENT
        );
        assert_eq!(
            omni_call_media_sender_push_i420(lease, y.as_ptr(), 16, y.as_ptr(), -8, y.as_ptr(), 8, 16, 16, null, null),
            OMNI_CALL_MEDIA_INVALID_ARGUMENT
        );

        let bgra = [0u8; 16 * 16 * 4];
        let (mut width, mut height) = (0i32, 0i32);
        let mut sent_bgra = false;
        for _ in 0..120 {
            let code = omni_call_media_sender_push_bgra(lease, bgra.as_ptr(), 64, 16, 16, &mut width, &mut height);
            assert!(code == OMNI_CALL_MEDIA_OK || code == OMNI_CALL_MEDIA_SKIPPED, "bgra push: {code}");
            if code == OMNI_CALL_MEDIA_OK {
                sent_bgra = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(sent_bgra, "a BGRA frame was encoded");
        assert_eq!((width, height), (16, 16));
        let (u, v) = ([0u8; 8 * 8], [0u8; 8 * 8]);
        let mut sent_i420 = false;
        for _ in 0..120 {
            let code = omni_call_media_sender_push_i420(
                lease, y.as_ptr(), 16, u.as_ptr(), 8, v.as_ptr(), 8, 16, 16, null, null,
            );
            assert!(code == OMNI_CALL_MEDIA_OK || code == OMNI_CALL_MEDIA_SKIPPED, "i420 push: {code}");
            if code == OMNI_CALL_MEDIA_OK {
                sent_i420 = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(sent_i420, "an I420 frame was encoded");
        assert!(call.engine.state.lock().unwrap().pushes >= 2);
        omni_call_media_lease_release(lease);
        omni_app_free(handle);
    }

    #[test]
    fn a_drain_into_a_buffer_too_small_keeps_the_frame_for_the_next_drain() {
        let handle = new_core();
        let dialog = approved_dialog(handle, "drain");
        let call = start_call(handle, &dialog, video_both_ways(&dialog));
        wait_for_sender(&call);
        let mut lease = 0;
        wait_until("a receiver", || {
            call.engine.state.lock().unwrap().receiver_wanted = true;
            lease = omni_call_media_receiver_lease_acquire(handle);
            lease != 0
        });
        let frame: Vec<u8> = (0..16).collect();
        call.engine.state.lock().unwrap().frames.push_back(frame.clone());
        let mut small = [0u8; 4];
        let mut len = 0usize;
        let code = omni_call_media_receiver_drain_bgra(lease, small.as_mut_ptr(), small.len(), &mut len, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut());
        assert_eq!(code, OMNI_CALL_MEDIA_BUFFER_TOO_SMALL);
        assert_eq!(len, 16, "the size it needs");
        let mut buffer = vec![0u8; len];
        let (mut width, mut height, mut rtp, mut timestamp) = (0i32, 0i32, 0u32, 0i64);
        let code = omni_call_media_receiver_drain_bgra(
            lease, buffer.as_mut_ptr(), buffer.len(), &mut len, &mut width, &mut height, &mut rtp, &mut timestamp,
        );
        assert_eq!(code, OMNI_CALL_MEDIA_OK);
        assert_eq!(buffer, frame, "the kept frame, not a newer one");
        assert_eq!((width, height, rtp, timestamp), (2, 2, 7, 9));
        assert_eq!(
            omni_call_media_receiver_drain_bgra(lease, buffer.as_mut_ptr(), buffer.len(), &mut len, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut()),
            OMNI_CALL_MEDIA_SKIPPED,
            "nothing more due"
        );
        omni_call_media_lease_release(lease);
        omni_app_free(handle);
    }

    #[test]
    fn wait_change_with_nothing_changing_returns_after_its_timeout() {
        let handle = new_core();
        let dialog = approved_dialog(handle, "wait");
        start_call(handle, &dialog, waiting(&dialog));
        let seen = u64::MAX - 1;
        let started = Instant::now();
        let change = omni_call_media_wait_change(handle, seen, 300);
        let waited = started.elapsed();
        assert!(waited >= Duration::from_millis(300), "waited {waited:?}");
        assert!(waited < Duration::from_secs(5), "waited {waited:?}");
        assert!(change <= seen && change > 0, "the current change, {change}");
        omni_app_free(handle);
    }

    // ---- The JSON the shell sends and reads: the mirror of CallMediaContractTests in the shell ----

    /// The setup the shell sends, with every field. The same text is in CallMediaContractTests.
    const SHELL_SETUP: &str = r#"{"dialog_key":"dialog:x","preferences":{"codec":"up_to_h265","resolution":{"width":1280,"height":720},"frame_rate":"fps60","bitrate":"max","encode_device_key":"enc","decode_device_key":"dec"},"facts":{"camera_formats":[{"width":1280,"height":720,"fps":30,"pixel_format":"nv12"}],"probe":{"native_session_scaffold":true,"hardware_codecs":["H264"]},"can_share_screen":true,"on_battery":false,"cpu_load":"medium"},"start_muted":true,"sound":"computer_in","camera_not_needed":true,"microphone_id":"mic","speaker_id":"spk"}"#;

    /// Each command the shell's factories build, in their order.
    const SHELL_COMMANDS: [&str; 14] = [
        r#"{"command":"set_muted","muted":true}"#,
        r#"{"command":"want_video","want":"none"}"#,
        r#"{"command":"want_video","want":"camera"}"#,
        r#"{"command":"want_video","want":"screen","source":{"width":1920,"height":1080},"requested":{"width":1280,"height":720}}"#,
        r#"{"command":"want_video","want":"stop_screen_share"}"#,
        r#"{"command":"video_source_started","generation":3,"declared_fps":30}"#,
        r#"{"command":"video_source_started","generation":4}"#,
        r#"{"command":"video_source_failed","generation":5,"reason":"busy"}"#,
        r#"{"command":"update_preferences","preferences":{"codec":"h264"}}"#,
        r#"{"command":"update_platform_facts","facts":{"camera_formats":[],"can_share_screen":false,"on_battery":true,"cpu_load":"high"}}"#,
        r#"{"command":"set_screen_share_resolution","width":1280,"height":720}"#,
        r#"{"command":"set_playback_volume","volume":0.5}"#,
        r#"{"command":"set_share_sound","on":true}"#,
        r#"{"command":"set_share_volume","volume":0.5}"#,
    ];

    /// The core's snapshot as the shell reads it.
    const CORE_SNAPSHOT: &str = r#"{"dialog_key":"dialog:x","change":7,"running":true,"path_lost":false,"remote_video_present":true,"wanted_video_source":{"kind":"camera","width":1280,"height":720,"fps":30,"pixel_format":"nv12","generation":2},"local_video_active":true,"camera_requested":true,"screen_share_requested":false,"share_sound":"on","share_sound_arrives":true,"muted":false,"microphone_silent":true,"hardware_fault":true,"degrade":"microphone_closed","sender_epoch":3,"receiver_epoch":4,"send_target":{"width":960,"height":540,"fps":30,"bitrate_bps":1200000},"encoder":"NVENC","group_senders":[{"tag":"0102030405060708","epoch":2,"has_video":true,"shown_codec":"av1"}],"diagnostics":"d"}"#;

    #[test]
    fn ffi_call_media_json_contract_holds_both_ways() {
        use crate::{CallMediaCommandDto, CallMediaSetupDto};

        let setup = serde_json::from_str::<CallMediaSetupDto>(SHELL_SETUP)
            .expect("the shell's setup parses")
            .into_setup()
            .expect("and is a valid setup");
        assert_eq!(setup.dialog_key, "dialog:x");
        assert!(setup.start_muted && setup.camera_not_needed && setup.sound == omni_call_media::CallSound::PlaysComputerSound);
        assert_eq!((setup.microphone_id.as_deref(), setup.speaker_id.as_deref()), (Some("mic"), Some("spk")));
        assert_eq!(setup.preferences.codec, omni_call_media::passport::CodecPreference::UpToH265);
        assert_eq!(setup.preferences.frame_rate, omni_call_media::passport::FrameRatePreference::Fps60);
        assert_eq!(setup.preferences.bitrate, omni_types::RealtimeVideoBitrateLevel::Max);
        assert_eq!(setup.preferences.encode_device_key.as_deref(), Some("enc"));
        assert_eq!(setup.facts.cpu_load, omni_types::RealtimeCpuLoad::Medium);
        assert!(setup.facts.can_share_screen && !setup.facts.on_battery);
        assert_eq!(setup.facts.camera_formats.len(), 1);
        assert!(setup.facts.probe.native_session);
        assert_eq!(setup.facts.probe.hardware_encode, vec!["H264".to_string()]);

        let commands: Vec<CallMediaCommandDto> = SHELL_COMMANDS
            .iter()
            .map(|json| serde_json::from_str(json).unwrap_or_else(|error| panic!("{json}: {error}")))
            .collect();
        assert!(matches!(commands[0], CallMediaCommandDto::SetMuted { muted: true }));
        assert!(matches!(&commands[3], CallMediaCommandDto::WantVideo { want, source: Some(source), requested: Some(requested) }
            if want == "screen" && (source.width, source.height, requested.width, requested.height) == (1920, 1080, 1280, 720)));
        assert!(matches!(commands[5], CallMediaCommandDto::VideoSourceStarted { generation: 3, declared_fps: Some(30) }));
        assert!(matches!(commands[6], CallMediaCommandDto::VideoSourceStarted { generation: 4, declared_fps: None }));
        assert!(matches!(&commands[7], CallMediaCommandDto::VideoSourceFailed { generation: 5, reason } if reason == "busy"));
        assert!(matches!(commands[10], CallMediaCommandDto::SetScreenShareResolution { width: 1280, height: 720 }));
        assert!(matches!(commands[11], CallMediaCommandDto::SetPlaybackVolume { volume } if volume == 0.5));
        for command in commands {
            match command {
                CallMediaCommandDto::UpdatePreferences { preferences } => {
                    assert_eq!(
                        preferences.into_preferences().unwrap().codec,
                        omni_call_media::passport::CodecPreference::H264
                    );
                }
                CallMediaCommandDto::UpdatePlatformFacts { facts } => {
                    let facts = facts.into_facts().unwrap();
                    assert!(facts.on_battery && facts.camera_formats.is_empty());
                    assert_eq!(facts.cpu_load, omni_types::RealtimeCpuLoad::High);
                }
                _ => {}
            }
        }

        let snapshot = crate::CallMediaSnapshotDto {
            dialog_key: "dialog:x".into(),
            change: 7,
            running: true,
            path_lost: false,
            remote_video_present: true,
            wanted_video_source: Some(crate::CallMediaVideoSourceDto {
                kind: "camera",
                width: 1280,
                height: 720,
                fps: 30,
                pixel_format: RealtimeVideoPixelFormat::Nv12,
                generation: 2,
            }),
            local_video_active: true,
            camera_requested: true,
            screen_share_requested: false,
            share_sound: "on",
            share_sound_arrives: true,
            muted: false,
            microphone_silent: true,
            hardware_fault: true,
            degrade: Some("microphone_closed"),
            sender_epoch: 3,
            receiver_epoch: 4,
            send_target: crate::CallMediaSendTargetDto { width: 960, height: 540, fps: 30, bitrate_bps: 1_200_000 },
            encoder: Some("NVENC".into()),
            group_senders: vec![crate::CallMediaGroupSenderDto { tag: "0102030405060708".into(), epoch: 2, has_video: true, shown_codec: Some("av1".into()) }],
            diagnostics: "d".into(),
        };
        assert_eq!(serde_json::to_string(&snapshot).unwrap(), CORE_SNAPSHOT);
        assert_eq!(
            serde_json::to_string(&crate::CallMediaStartedDto { already_running: false, replaced: true }).unwrap(),
            r#"{"already_running":false,"replaced":true}"#
        );
        assert_eq!(
            serde_json::to_string(&crate::CallMediaStoppedDto { stopped: true }).unwrap(),
            r#"{"stopped":true}"#
        );

        // Negative half: a field the shell might misspell or a value it might invent is refused,
        // not read as a default.
        assert!(serde_json::from_str::<CallMediaCommandDto>(r#"{"command":"setMuted","muted":true}"#).is_err());
        assert!(serde_json::from_str::<CallMediaSetupDto>(r#"{"dialog_key":"d","facts":{"cpu_load":"extreme"}}"#).is_err());
        assert!(serde_json::from_str::<CallMediaSetupDto>(r#"{"dialog_key":"d","preferences":{"bitrate":"huge"}}"#).is_err());
    }
}
