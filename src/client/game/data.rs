use std::{
    collections::{BTreeMap, VecDeque},
    time::Duration,
};

use base::{
    linked_hash_map_view::{FxLinkedHashMap, FxLinkedHashSet},
    network_string::NetworkString,
};
use binds::binds::{
    BindAction, BindActionsCharacter, BindActionsLocalPlayer, bind_to_str,
    gen_local_player_action_hash_map, gen_local_player_action_hash_map_rev, syn_to_bind,
};
use client_types::console::{ConsoleEntry, entries_to_parser};
use command_parser::parser::{self, Command, CommandType, ParserCache, Syn};
use game_base::{
    network::{
        messages::{MsgClSnapshotAck, PlayerInputChainable},
        types::chat::NetChatMsg,
    },
    player_input::PlayerInput,
};
use game_config::config::ConfigGame;
use game_interface::{
    interface::GameStateServerOptions,
    types::{
        game::GameTickType,
        id_types::{CharacterId, PlayerId},
        input::{CharacterInputInfo, CharacterInputMethodFlags, cursor::CharacterInputCursor},
        render::character::CharacterInfo,
        snapshot::SnapshotLocalPlayers,
        weapons::WeaponType,
    },
    votes::{MAX_CATEGORY_NAME_LEN, MapVote, MapVoteKey, MiscVote, MiscVoteKey, VoteState, Voted},
};
use input_binds::binds::{BindKey, Binds, MouseExtra};
use math::math::vector::{dvec2, luffixed};
use native::native::{KeyCode, MouseButton, PhysicalKey};
use pool::{
    datatypes::{PoolFxLinkedHashMap, PoolVec, PoolVecDeque},
    mt_datatypes::PoolCow,
    pool::Pool,
    rc::PoolRc,
};
use prediction_timer::prediction_timing::PredictionTimer;
use tracing::instrument;

use crate::{
    client::input::input_handling::DeviceToLocalPlayerIndex,
    localplayer::{
        ClientPlayer, ClientPlayerInputPerTick, LocalPlayers,
        dummy_control::{DummyControlState, DummyHammerState},
    },
};

#[derive(Debug)]
pub struct SnapshotStorageItem {
    pub snapshot: Vec<u8>,
    pub monotonic_tick: GameTickType,
}

#[derive(Debug, Default)]
pub struct NetworkByteStats {
    pub last_timestamp: Duration,
    pub last_bytes_sent: u64,
    pub last_bytes_recv: u64,
    pub bytes_per_sec_sent: luffixed,
    pub bytes_per_sec_recv: luffixed,
}

#[derive(Debug, Clone, Copy)]
pub enum ClientConnectedPlayer {
    Connecting {
        owns_dummies: bool,
        is_dummy: bool,
    },
    Connected {
        owns_dummies: bool,
        is_dummy: bool,
        player_id: PlayerId,
    },
}

pub struct LocalPlayerGameData {
    pub local_players: LocalPlayers,
    pub expected_local_players: FxLinkedHashMap<u64, ClientConnectedPlayer>,
    pub local_player_id_counter: u64,
    /// This effictively is the current player (either main player or dummy)
    pub active_local_player_id: u64,
}

impl LocalPlayerGameData {
    #[instrument(level = "trace", skip_all)]
    pub fn active_local_player(&self) -> Option<(&PlayerId, &ClientPlayer)> {
        self.expected_local_players
            .get(&self.active_local_player_id)
            .and_then(|p| match p {
                ClientConnectedPlayer::Connecting { .. } => None,
                ClientConnectedPlayer::Connected { player_id, .. } => {
                    self.local_players.get(player_id).map(|p| (player_id, p))
                }
            })
    }

    #[instrument(level = "trace", skip_all)]
    pub fn active_local_player_mut(&mut self) -> Option<(&PlayerId, &mut ClientPlayer)> {
        self.expected_local_players
            .get(&self.active_local_player_id)
            .and_then(|p| match p {
                ClientConnectedPlayer::Connecting { .. } => None,
                ClientConnectedPlayer::Connected { player_id, .. } => self
                    .local_players
                    .get_mut(player_id)
                    .map(|p| (player_id, p)),
            })
    }

    #[instrument(level = "trace", skip_all)]
    pub fn inactive_local_players(&self) -> impl Iterator<Item = (&PlayerId, &ClientPlayer)> {
        self.expected_local_players
            .iter()
            .filter(|&(&id, _)| id != self.active_local_player_id)
            .filter_map(|(_, p)| match p {
                ClientConnectedPlayer::Connecting { .. } => None,
                ClientConnectedPlayer::Connected { player_id, .. } => {
                    self.local_players.get(player_id).map(|p| (player_id, p))
                }
            })
    }

    #[instrument(level = "trace", skip_all)]
    pub fn first_inactive_local_players_mut(&mut self) -> Option<(&PlayerId, &mut ClientPlayer)> {
        let local_players = &mut self.local_players;
        self.expected_local_players
            .iter()
            .filter(|&(&id, _)| id != self.active_local_player_id)
            .filter_map(|(_, p)| match p {
                ClientConnectedPlayer::Connecting { .. } => None,
                ClientConnectedPlayer::Connected { player_id, .. } => Some(player_id),
            })
            .next()
            .and_then(|player_id| local_players.get_mut(player_id).map(|p| (player_id, p)))
    }
}

pub struct GameData {
    pub local: LocalPlayerGameData,
    pub dummy_control: DummyControlState,

    /// Snapshot that still has to be acknowledged.
    pub snap_acks: Vec<MsgClSnapshotAck>,

    pub device_to_local_player_index: DeviceToLocalPlayerIndex, // TODO: keyboard and mouse are different devices
    pub input_per_tick: ClientPlayerInputPerTick,

    /// This is only used to make sure old snapshots are not handled.
    pub handled_snap_id: Option<u64>,
    pub last_snap: Option<(PoolCow<'static, [u8]>, GameTickType)>,

    /// Only interesting for future tick prediction
    pub cur_state_snap: Option<PoolCow<'static, [u8]>>,

    /// Ever increasing id for sending input packages.
    pub input_id: u64,

    /// last (few) snapshot diffs & id client used
    pub snap_storage: BTreeMap<u64, SnapshotStorageItem>,

    /// Last snapshots (only for unpredicted gameplay)
    pub last_snaps: BTreeMap<GameTickType, Vec<u8>>,

    /// A tracker of sent inputs and their time
    /// used to evaluate the estimated RTT/ping.
    pub sent_input_ids: BTreeMap<u64, Duration>,

    pub prediction_timer: PredictionTimer,
    pub net_byte_stats: NetworkByteStats,
    pub last_keep_alive_id_and_time: (Option<u64>, Duration),

    pub last_game_tick: Duration,
    pub last_frame_time: Duration,
    pub intra_tick_time: Duration,

    pub chat_msgs_pool: Pool<VecDeque<NetChatMsg>>,
    pub chat_msgs: PoolVecDeque<NetChatMsg>,
    pub player_inp_pool: Pool<FxLinkedHashMap<PlayerId, PlayerInput>>,
    pub player_snap_pool: Pool<Vec<u8>>,
    pub player_inputs_state_pool: Pool<FxLinkedHashMap<PlayerId, CharacterInputInfo>>,
    pub player_ids_pool: Pool<FxLinkedHashSet<PlayerId>>,

    /// current vote in the game and the network timestamp when it arrived
    pub vote: Option<(PoolRc<VoteState>, Option<Voted>, Duration)>,

    pub map_votes: BTreeMap<NetworkString<MAX_CATEGORY_NAME_LEN>, BTreeMap<MapVoteKey, MapVote>>,
    pub has_unfinished_map_votes: bool,
    pub misc_votes: BTreeMap<NetworkString<MAX_CATEGORY_NAME_LEN>, BTreeMap<MiscVoteKey, MiscVote>>,

    pub cached_character_infos: PoolFxLinkedHashMap<CharacterId, CharacterInfo>,
}

impl GameData {
    /// Return the tick to replay to before the next input is assigned.
    pub(super) fn update_prediction_clock(
        &mut self,
        snapshot_tick: GameTickType,
        snapshot_time: Duration,
        predicted_tick: GameTickType,
        frame_start: Duration,
        tick_time: Duration,
        refresh_rate: u64,
    ) -> GameTickType {
        let first = self.handled_snap_id.is_none();
        if first {
            // Waiting for a snapshot is not a frame. Until we have measured a
            // gameplay frame, allow one frame at the configured cap (0 = uncapped).
            self.last_frame_time = frame_start;
            if let Some(nanos) = 1_000_000_000u64.checked_div(refresh_rate) {
                self.prediction_timer
                    .add_frametime(Duration::from_nanos(nanos).min(tick_time), frame_start);
            }
        }

        let target = self.prediction_timer.pred_max_smoothing(tick_time);
        if !first && snapshot_tick <= predicted_tick {
            let ticks_ahead = predicted_tick - snapshot_tick;
            let time_diff = ticks_ahead as f64 * tick_time.as_secs_f64()
                + snapshot_time.as_secs_f64()
                - self.last_game_tick.as_secs_f64()
                - target.as_secs_f64();
            self.prediction_timer.add_snap(time_diff, snapshot_time);
            return predicted_tick;
        }

        // On startup or when a snapshot overtakes prediction, anchor directly
        // to its receive time. Keep fractional progress for interpolation.
        self.prediction_timer.reset_snap_timing(snapshot_time);
        let origin = snapshot_time.saturating_sub(target);
        let elapsed = frame_start.saturating_sub(origin);
        // Match the replay limit in advance_game_state, even after a long stall.
        let ticks = elapsed.min(Duration::from_secs(3)).as_nanos() / tick_time.as_nanos();
        let remainder = Duration::from_nanos((elapsed.as_nanos() % tick_time.as_nanos()) as u64);
        self.last_game_tick = origin.max(frame_start - remainder);
        snapshot_tick + ticks as GameTickType
    }

    pub fn new(
        cur_time: Duration,
        prediction_timer: PredictionTimer,
        local: LocalPlayerGameData,
    ) -> Self {
        let chat_and_system_msgs_pool = Pool::with_capacity(2);

        Self {
            local,
            dummy_control: Default::default(),

            snap_acks: Vec::with_capacity(16),

            input_id: 0,
            last_snap: None,

            cur_state_snap: None,

            snap_storage: Default::default(),
            last_snaps: Default::default(),

            device_to_local_player_index: Default::default(),
            input_per_tick: Default::default(),

            sent_input_ids: Default::default(),

            handled_snap_id: None,
            prediction_timer,
            net_byte_stats: Default::default(),

            last_game_tick: cur_time,
            intra_tick_time: Duration::ZERO,
            last_frame_time: cur_time,

            chat_msgs: chat_and_system_msgs_pool.new(),
            chat_msgs_pool: chat_and_system_msgs_pool,
            player_inp_pool: Pool::with_capacity(64),
            player_snap_pool: Pool::with_capacity(2),
            player_inputs_state_pool: Pool::with_capacity(2),
            player_ids_pool: Pool::with_capacity(4),

            last_keep_alive_id_and_time: (None, cur_time),

            vote: None,
            map_votes: Default::default(),
            has_unfinished_map_votes: false,
            misc_votes: Default::default(),

            cached_character_infos: PoolFxLinkedHashMap::new_without_pool(),
        }
    }
}

impl GameData {
    fn default_binds(mut on_bind: impl FnMut(&[BindKey], Vec<BindAction>)) {
        for (keys, actions) in [
            (
                &[BindKey::Key(PhysicalKey::Code(KeyCode::KeyA))],
                vec![BindAction::LocalPlayer(BindActionsLocalPlayer::Character(
                    BindActionsCharacter::MoveLeft,
                ))],
            ),
            (
                &[BindKey::Key(PhysicalKey::Code(KeyCode::KeyD))],
                vec![BindAction::LocalPlayer(BindActionsLocalPlayer::Character(
                    BindActionsCharacter::MoveRight,
                ))],
            ),
            (
                &[BindKey::Key(PhysicalKey::Code(KeyCode::Space))],
                vec![BindAction::LocalPlayer(BindActionsLocalPlayer::Character(
                    BindActionsCharacter::Jump,
                ))],
            ),
            (
                &[BindKey::Key(PhysicalKey::Code(KeyCode::Escape))],
                vec![BindAction::LocalPlayer(BindActionsLocalPlayer::OpenMenu)],
            ),
            (
                &[BindKey::Mouse(MouseButton::Left)],
                vec![BindAction::LocalPlayer(BindActionsLocalPlayer::Character(
                    BindActionsCharacter::Fire,
                ))],
            ),
            (
                &[BindKey::Mouse(MouseButton::Right)],
                vec![BindAction::LocalPlayer(BindActionsLocalPlayer::Character(
                    BindActionsCharacter::Hook,
                ))],
            ),
            (
                &[BindKey::Extra(MouseExtra::WheelDown)],
                vec![BindAction::LocalPlayer(BindActionsLocalPlayer::Character(
                    BindActionsCharacter::PrevWeapon,
                ))],
            ),
            (
                &[BindKey::Extra(MouseExtra::WheelUp)],
                vec![BindAction::LocalPlayer(BindActionsLocalPlayer::Character(
                    BindActionsCharacter::NextWeapon,
                ))],
            ),
            (
                &[BindKey::Key(PhysicalKey::Code(KeyCode::Digit1))],
                vec![BindAction::LocalPlayer(BindActionsLocalPlayer::Character(
                    BindActionsCharacter::Weapon(WeaponType::Hammer),
                ))],
            ),
            (
                &[BindKey::Key(PhysicalKey::Code(KeyCode::Digit2))],
                vec![BindAction::LocalPlayer(BindActionsLocalPlayer::Character(
                    BindActionsCharacter::Weapon(WeaponType::Gun),
                ))],
            ),
            (
                &[BindKey::Key(PhysicalKey::Code(KeyCode::Digit3))],
                vec![
                    BindAction::LocalPlayer(BindActionsLocalPlayer::Character(
                        BindActionsCharacter::Weapon(WeaponType::Shotgun),
                    )),
                    BindAction::LocalPlayer(BindActionsLocalPlayer::Character(
                        BindActionsCharacter::Weapon(WeaponType::Puller),
                    )),
                ],
            ),
            (
                &[BindKey::Key(PhysicalKey::Code(KeyCode::Digit4))],
                vec![BindAction::LocalPlayer(BindActionsLocalPlayer::Character(
                    BindActionsCharacter::Weapon(WeaponType::Grenade),
                ))],
            ),
            (
                &[BindKey::Key(PhysicalKey::Code(KeyCode::Digit5))],
                vec![BindAction::LocalPlayer(BindActionsLocalPlayer::Character(
                    BindActionsCharacter::Weapon(WeaponType::Laser),
                ))],
            ),
            (
                &[BindKey::Key(PhysicalKey::Code(KeyCode::KeyS))],
                vec![BindAction::LocalPlayer(
                    BindActionsLocalPlayer::ShowHookCollision,
                )],
            ),
            (
                &[BindKey::Key(PhysicalKey::Code(KeyCode::KeyG))],
                vec![BindAction::LocalPlayer(
                    BindActionsLocalPlayer::ToggleDummyCopyMoves,
                )],
            ),
            (
                &[BindKey::Key(PhysicalKey::Code(KeyCode::KeyH))],
                vec![BindAction::LocalPlayer(
                    BindActionsLocalPlayer::ToggleDummyHammerFly,
                )],
            ),
            (
                &[BindKey::Key(PhysicalKey::Code(KeyCode::Enter))],
                vec![BindAction::LocalPlayer(
                    BindActionsLocalPlayer::ActivateChatInput,
                )],
            ),
            (
                &[BindKey::Key(PhysicalKey::Code(KeyCode::KeyT))],
                vec![BindAction::LocalPlayer(
                    BindActionsLocalPlayer::ActivateChatInput,
                )],
            ),
            (
                &[BindKey::Key(PhysicalKey::Code(KeyCode::KeyU))],
                vec![BindAction::LocalPlayer(
                    BindActionsLocalPlayer::ShowChatHistory,
                )],
            ),
            (
                &[BindKey::Key(PhysicalKey::Code(KeyCode::KeyY))],
                vec![BindAction::LocalPlayer(
                    BindActionsLocalPlayer::ActivateSideOrStageChatInput,
                )],
            ),
            (
                &[BindKey::Key(PhysicalKey::Code(KeyCode::KeyI))],
                vec![BindAction::LocalPlayer(
                    BindActionsLocalPlayer::ActivateWhisperChatInput,
                )],
            ),
            (
                &[BindKey::Key(PhysicalKey::Code(KeyCode::Tab))],
                vec![BindAction::LocalPlayer(
                    BindActionsLocalPlayer::ShowScoreboard,
                )],
            ),
            (
                &[BindKey::Key(PhysicalKey::Code(KeyCode::ShiftLeft))],
                vec![BindAction::LocalPlayer(
                    BindActionsLocalPlayer::ShowEmoteWheel,
                )],
            ),
            (
                &[BindKey::Key(PhysicalKey::Code(KeyCode::ShiftRight))],
                vec![BindAction::LocalPlayer(
                    BindActionsLocalPlayer::ShowSpectatorSelection,
                )],
            ),
            (
                &[BindKey::Mouse(MouseButton::Middle)],
                vec![BindAction::LocalPlayer(
                    BindActionsLocalPlayer::ShowSpectatorSelection,
                )],
            ),
            (
                &[BindKey::Key(PhysicalKey::Code(KeyCode::KeyK))],
                vec![BindAction::LocalPlayer(BindActionsLocalPlayer::Kill)],
            ),
            (
                &[BindKey::Key(PhysicalKey::Code(KeyCode::KeyQ))],
                vec![BindAction::LocalPlayer(
                    BindActionsLocalPlayer::PhasedFreeCam,
                )],
            ),
            (
                &[BindKey::Key(PhysicalKey::Code(KeyCode::KeyP))],
                vec![BindAction::LocalPlayer(BindActionsLocalPlayer::FreeCam)],
            ),
            (
                &[BindKey::Key(PhysicalKey::Code(KeyCode::Pause))],
                vec![BindAction::LocalPlayer(BindActionsLocalPlayer::FreeCam)],
            ),
            (
                &[BindKey::Key(PhysicalKey::Code(KeyCode::F3))],
                vec![BindAction::LocalPlayer(BindActionsLocalPlayer::VoteYes)],
            ),
            (
                &[BindKey::Key(PhysicalKey::Code(KeyCode::F4))],
                vec![BindAction::LocalPlayer(BindActionsLocalPlayer::VoteNo)],
            ),
            (
                &[BindKey::Key(PhysicalKey::Code(KeyCode::NumpadSubtract))],
                vec![BindAction::LocalPlayer(BindActionsLocalPlayer::ZoomOut)],
            ),
            (
                &[BindKey::Key(PhysicalKey::Code(KeyCode::NumpadAdd))],
                vec![BindAction::LocalPlayer(BindActionsLocalPlayer::ZoomIn)],
            ),
            (
                &[BindKey::Key(PhysicalKey::Code(KeyCode::NumpadMultiply))],
                vec![BindAction::LocalPlayer(BindActionsLocalPlayer::ZoomReset)],
            ),
            (
                &[BindKey::Key(PhysicalKey::Code(KeyCode::PageUp))],
                vec![BindAction::Command(Command {
                    ident: "toggle".into(),
                    cmd_text: "toggle".into(),
                    cmd_range: 0..0,
                    args: vec![(
                        Syn::Command(Box::new(Command {
                            ident: "map.physics_layer_opacity".into(),
                            cmd_text: "map.physics_layer_opacity".into(),
                            cmd_range: 0..0,
                            args: vec![
                                (Syn::Number(0.to_string()), 0..0),
                                (Syn::Number(100.to_string()), 0..0),
                            ],
                        })),
                        0..0,
                    )],
                })],
            ),
        ] {
            on_bind(keys, actions);
        }
    }

    pub fn init_local_player_binds(
        config: &mut ConfigGame,
        binds: &mut Binds<Vec<BindAction>>,
        is_dummy: bool,
        console_entries: &[ConsoleEntry],
        cache: &ParserCache,
    ) {
        let map = gen_local_player_action_hash_map();

        if let Some(player) = if is_dummy {
            if config.profiles.dummy.copy_binds_from_main {
                config.players.get_mut(config.profiles.main as usize)
            } else {
                config.players.get_mut(config.profiles.dummy.index as usize)
            }
        } else {
            config.players.get_mut(config.profiles.main as usize)
        } {
            for bind in &player.binds {
                let cmds = parser::parse(bind, &entries_to_parser(console_entries), cache);
                for cmd in &cmds {
                    match cmd {
                        CommandType::Full(cmd) => match syn_to_bind(&cmd.args, &map) {
                            Ok((keys, actions)) => {
                                binds.register_bind(&keys, actions);
                            }
                            Err(err) => {
                                log::info!(
                                    "ignored invalid bind (syntax error): {bind}, err: {err}"
                                );
                            }
                        },
                        CommandType::Partial(err) => {
                            log::info!("ignored invalid bind: {bind}, err: {err}");
                        }
                    }
                }
            }

            if player.binds.is_empty() {
                let map = gen_local_player_action_hash_map_rev();
                Self::default_binds(|keys, actions| {
                    binds.register_bind(keys, actions);
                });
                Self::default_binds(|keys, actions| {
                    player.binds.push(bind_to_str(keys, actions, &map));
                });
            }
        }
    }

    pub fn handle_local_players_from_snapshot(
        local_players: &mut LocalPlayers,
        expected_local_players: &FxLinkedHashMap<u64, ClientConnectedPlayer>,
        config: &mut ConfigGame,
        console_entries: &[ConsoleEntry],
        mut snap_local_players: SnapshotLocalPlayers,
        cache: &ParserCache,
        options: &GameStateServerOptions,
    ) {
        local_players.retain_with_order(|player_id, _| {
            if let Some(ClientConnectedPlayer::Connected {
                player_id: client_player_id,
                ..
            }) = snap_local_players
                .get(player_id)
                .and_then(|p| expected_local_players.get(&p.id))
            {
                client_player_id == player_id
            } else {
                false
            }
        });
        snap_local_players.drain().for_each(|(id, snap_player)| {
            let Some(ClientConnectedPlayer::Connected {
                player_id: client_player_id,
                is_dummy,
                owns_dummies,
            }) = expected_local_players.get(&snap_player.id)
            else {
                return;
            };
            if *client_player_id != id {
                return;
            }
            if !local_players.contains_key(&id) {
                let cursor_pos = dvec2::new(5.0, 0.0);
                let mut local_player: ClientPlayer = ClientPlayer {
                    is_dummy: *is_dummy,
                    is_dummies_owner: *owns_dummies,
                    zoom: options
                        .forced_ingame_camera_zoom
                        .map(|z| z.as_f64() as f32)
                        .unwrap_or(1.0),
                    input: {
                        let mut inp = PlayerInput::default();
                        inp.inp
                            .cursor
                            .set(CharacterInputCursor::from_vec2(&cursor_pos));
                        inp
                    },
                    cursor_pos,
                    player_cursor_pos: cursor_pos,
                    ..Default::default()
                };
                let binds = &mut local_player.binds;
                Self::init_local_player_binds(config, binds, *is_dummy, console_entries, cache);

                local_players.insert(id, local_player);
            }
            // sort
            local_players.to_back(&id);
        });
    }

    #[instrument(level = "trace", skip_all)]
    pub fn get_and_update_latest_input(
        &mut self,
        cur_time: Duration,
        time_per_tick: Duration,
        ticks_to_send: GameTickType,
        tick_of_inp: GameTickType,
        player_inputs: &mut FxLinkedHashMap<PlayerId, PoolVec<PlayerInputChainable>>,
        player_inputs_chainable_pool: &Pool<Vec<PlayerInputChainable>>,
        force_send_input_per_tick: bool,
    ) {
        let mut handle_character =
            |local_player_id: &CharacterId, local_player: &mut ClientPlayer, is_dummy: bool| {
                // A 20 ms throttle would wait two frames at 60 FPS. Legacy servers
                // require exactly one input per intended tick, even if input changes.
                if force_send_input_per_tick
                    && local_player.sent_input_time.is_some()
                    && tick_of_inp <= local_player.sent_inp_tick
                {
                    return;
                }
                let should_send_rates = local_player
                    .sent_input_time
                    .is_none_or(|time| cur_time - time >= time_per_tick);
                let consumable_input_changed =
                    local_player.sent_input.inp.consumable != local_player.input.inp.consumable;
                let send_new_input =
                    force_send_input_per_tick
                        || (consumable_input_changed
                            && (!local_player.input.inp.consumable.only_weapon_diff_changed(
                                &local_player.sent_input.inp.consumable,
                            ) || should_send_rates))
                        || local_player.sent_input.inp.state != local_player.input.inp.state
                        || (local_player.sent_input.inp.cursor != local_player.input.inp.cursor
                            && should_send_rates);
                let should_send_old_input =
                    tick_of_inp.saturating_sub(local_player.sent_inp_tick) < ticks_to_send;
                if send_new_input || (should_send_old_input && should_send_rates) {
                    local_player.sent_input_time = Some(cur_time);

                    if send_new_input {
                        local_player.sent_inp_tick = tick_of_inp;
                    }

                    let net_inp = &mut local_player.input;
                    // make sure dummy flag is set or unset
                    if is_dummy {
                        net_inp.inp.state.input_method_flags.set(
                            net_inp
                                .inp
                                .state
                                .input_method_flags
                                .union(CharacterInputMethodFlags::DUMMY),
                        );
                    } else {
                        net_inp.inp.state.input_method_flags.set(
                            net_inp
                                .inp
                                .state
                                .input_method_flags
                                .difference(CharacterInputMethodFlags::DUMMY),
                        );
                    }
                    net_inp.inc_version();
                    local_player.sent_input = *net_inp;

                    let player_input_chains = player_inputs
                        .entry(*local_player_id)
                        .or_insert_with_keep_order(|| player_inputs_chainable_pool.new());

                    for tick in
                        tick_of_inp.saturating_sub(ticks_to_send.saturating_sub(1))..=tick_of_inp
                    {
                        if tick != tick_of_inp {
                            // look for old inputs from previous ticks
                            if let Some(old_inp) = self
                                .input_per_tick
                                .get(&tick)
                                .and_then(|inps| inps.get(local_player_id))
                            {
                                player_input_chains.push(PlayerInputChainable {
                                    for_monotonic_tick: tick,
                                    inp: *old_inp,
                                });
                            }
                        } else {
                            player_input_chains.push(PlayerInputChainable {
                                for_monotonic_tick: tick_of_inp,
                                inp: *net_inp,
                            });
                        }
                    }
                }
            };

        let mut copied_input = None;

        // handle the active player first
        let active_player = self.local.active_local_player_mut();
        let active_player_id = active_player.as_ref().map(|&(&id, _)| id);
        if let Some((id, local_player)) = active_player {
            if self.dummy_control.dummy_copy_moves {
                copied_input = Some((
                    local_player
                        .input
                        .inp
                        .consumable
                        .diff(&local_player.sent_input.inp.consumable),
                    local_player.input.inp.state,
                    local_player.input.inp.cursor,
                    local_player.input.inp.viewport,
                ));
            }
            handle_character(id, local_player, false);
        }

        let local_players = &mut self.local.local_players;
        for (local_player_id, local_player) in local_players
            .iter_mut()
            .filter(|&(&id, _)| Some(id) != active_player_id)
        {
            if let DummyHammerState::Active { last_hammer } = &self.dummy_control.dummy_hammer
                && last_hammer
                    .is_none_or(|time| cur_time.saturating_sub(time) > Duration::from_millis(500))
            {
                let cursor = CharacterInputCursor::from_vec2(&local_player.cursor_pos_dummy);
                local_player.cursor_pos = local_player.cursor_pos_dummy;
                local_player.input.inp.cursor.set(cursor);
                local_player.input.inp.consumable.fire.add(1, cursor);
                local_player
                    .input
                    .inp
                    .consumable
                    .set_weapon_req(Some(WeaponType::Hammer));
                local_player
                    .input
                    .inp
                    .state
                    .input_method_flags
                    .set(CharacterInputMethodFlags::DUMMY);
            }
            if let Some((consumable, state, cursor, viewport)) = &copied_input {
                let mut inp = local_player.input.inp;
                if let Some((v, cursor)) = consumable.fire {
                    inp.consumable.fire.add(v.get(), cursor);
                }
                if let Some((v, cursor)) = consumable.hook {
                    inp.consumable.hook.add(v.get(), cursor);
                }
                if let Some(v) = consumable.weapon_req {
                    inp.consumable.set_weapon_req(Some(v));
                }
                if let Some(v) = consumable.weapon_diff {
                    inp.consumable.weapon_diff.add(v.get());
                }
                if let Some(v) = consumable.jump {
                    inp.consumable.jump.add(v.get());
                }
                inp.state = *state;
                inp.cursor = *cursor;
                inp.viewport = *viewport;
                inp.state
                    .input_method_flags
                    .set(CharacterInputMethodFlags::DUMMY);
                local_player
                    .input
                    .try_overwrite(&inp, local_player.input.version() + 1, true);
            }

            handle_character(
                local_player_id,
                local_player,
                local_player.is_dummy || local_player.is_dummies_owner,
            );
        }
        if let DummyHammerState::Active { last_hammer } = &mut self.dummy_control.dummy_hammer
            && last_hammer
                .is_none_or(|time| cur_time.saturating_sub(time) > Duration::from_millis(500))
        {
            *last_hammer = Some(cur_time);
        }
    }

    /// Whether the connection to the server is most likely dead
    pub fn is_likely_distconnected(&self, now: Duration) -> bool {
        now.saturating_sub(self.last_keep_alive_id_and_time.1) > Duration::from_secs(4)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use game_interface::types::id_gen::IdGenerator;

    const TICK: Duration = Duration::from_millis(20);

    fn game_data(ping: Duration) -> GameData {
        let start = Duration::from_secs(1);
        GameData::new(
            start,
            PredictionTimer::new(ping, start),
            LocalPlayerGameData {
                local_players: LocalPlayers::default(),
                expected_local_players: Default::default(),
                local_player_id_counter: 0,
                active_local_player_id: 0,
            },
        )
    }

    #[test]
    fn first_input_accounts_for_rtt_and_queued_snapshot() {
        let ms = Duration::from_millis;
        let mut data = game_data(ms(170));
        let received = ms(1369);
        let frame = ms(1382);
        let tick = data.update_prediction_clock(100, received, 0, frame, TICK, 144);
        assert_eq!(tick, 109);
        let target = ms(171) + Duration::from_nanos(1_000_000_000 / 144);
        assert_eq!(data.last_game_tick, received - target + TICK * 9);

        // Run the first frame and the next snapshot. The 382 ms wait must
        // never enter the timer's rolling maximum.
        data.prediction_timer
            .add_frametime(frame - data.last_frame_time, frame);
        data.handled_snap_id = Some(0);
        data.prediction_timer.add_frametime(ms(7), frame + ms(7));
        data.last_game_tick += TICK * 2;
        let next =
            data.update_prediction_clock(102, received + ms(40), 111, frame + ms(40), TICK, 144);
        assert_eq!(next, 111);
        assert_eq!(data.prediction_timer.max_frametime(), ms(7));
        assert_eq!(data.last_frame_time, frame);
    }

    #[test]
    fn low_frame_rate_allows_time_to_send_the_first_input() {
        let mut data = game_data(Duration::from_millis(13));
        let now = Duration::from_secs(2);
        assert_eq!(data.update_prediction_clock(0, now, 0, now, TICK, 60), 1);
    }

    #[test]
    fn overtaking_snapshot_discards_the_old_clock_correction() {
        let ms = Duration::from_millis;
        let mut data = game_data(ms(30));
        data.handled_snap_id = Some(1);
        data.prediction_timer.add_frametime(ms(7), ms(1500));
        data.prediction_timer.add_snap(-0.175, ms(1600));
        assert!(data.prediction_timer.smooth_adjustment_time < 0.0);

        let tick = data.update_prediction_clock(101, ms(2000), 100, ms(2005), TICK, 144);
        assert_eq!(tick, 103);
        assert_eq!(data.last_game_tick, ms(2002));
        assert_eq!(data.prediction_timer.smooth_adjustment_time(), 0.0);
        assert_eq!(data.prediction_timer.ping_max(), ms(30));
        assert_eq!(data.prediction_timer.max_frametime(), ms(7));
    }

    #[test]
    fn uncapped_start_and_resync_keep_the_fractional_tick() {
        let ms = Duration::from_millis;
        let mut data = game_data(ms(0));
        assert_eq!(
            data.update_prediction_clock(0, ms(2000), 0, ms(2000), TICK, 0),
            0
        );
        assert_eq!(data.last_game_tick, ms(1999));

        data.handled_snap_id = Some(0);
        assert_eq!(
            data.update_prediction_clock(1, ms(2020), 0, ms(7022), TICK, 0),
            151
        );
        assert_eq!(data.last_game_tick, ms(7019));
        assert_eq!(data.prediction_timer.smooth_adjustment_time, 0.0);
    }

    fn game_with_player() -> (GameData, PlayerId) {
        let mut data = game_data(Duration::ZERO);
        let player_id = IdGenerator::default().next_id();
        data.local
            .local_players
            .insert(player_id, ClientPlayer::default());
        data.local.expected_local_players.insert(
            0,
            ClientConnectedPlayer::Connected {
                player_id,
                is_dummy: false,
                owns_dummies: true,
            },
        );
        (data, player_id)
    }

    #[test]
    fn native_input_changes_can_be_sent_in_the_same_tick() {
        let (mut data, id) = game_with_player();
        let pool = Pool::with_capacity(1);
        let mut inputs = FxLinkedHashMap::default();
        for dir in [1, -1] {
            inputs.clear();
            let player = data.local.local_players.get_mut(&id).unwrap();
            player.input.inp.state.dir.set(dir);
            data.get_and_update_latest_input(Duration::ZERO, TICK, 3, 1, &mut inputs, &pool, false);
            assert!(inputs.contains_key(&id));
        }
    }

    #[test]
    fn forced_inputs_are_sent_once_per_intended_tick() {
        let (mut data, player_id) = game_with_player();
        let pool = Pool::with_capacity(1);
        let mut inputs = FxLinkedHashMap::default();
        for (elapsed, tick, send) in [
            (0, 1, true),
            (17, 1, false),
            (33, 2, true),
            (50, 3, true),
            (71, 3, false),
            (84, 5, true),
        ] {
            inputs.clear();
            if elapsed == 17 {
                let player = data.local.local_players.get_mut(&player_id).unwrap();
                player.input.inp.state.dir.set(1);
            }
            data.get_and_update_latest_input(
                Duration::from_millis(elapsed),
                TICK,
                3,
                tick,
                &mut inputs,
                &pool,
                true,
            );
            assert_eq!(
                inputs.contains_key(&player_id),
                send,
                "tick {tick} at {elapsed}ms"
            );
            if send {
                assert_eq!(inputs[&player_id].last().unwrap().for_monotonic_tick, tick);
            }
        }
    }
}
