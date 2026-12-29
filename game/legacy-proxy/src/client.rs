use std::{collections::BTreeMap, net::SocketAddr};

use anyhow::anyhow;
use arrayvec::ArrayVec;
use base::{hash::Hash, reduced_ascii_str::ReducedAsciiString};
use base_io::io::Io;
use game_interface::types::{
    character_info::NetworkCharacterInfo,
    input::{CharacterInput, CharacterInputMethodFlags},
};
use game_server::client::ServerClientPlayer;
use hexdump::hexdump_iter;
use libtw2_gamenet_ddnet::{
    msg::{Connless, Game, System, game, system},
    snap_obj,
};
use libtw2_net::{Net, net::Chunk, net::ChunkOrEvent, net::PeerId};
use libtw2_packer::with_packer;
use libtw2_snapshot::Manager;
use log::{Level, debug, log, log_enabled};

use crate::{ServerInfo, socket::Socket};

// The libtw2 decoder exposes the UUID constants but not the extension names
// required for NETMSG_ITIS. These are the names from its DDNet protocol spec.
fn extension_name(uuid: uuid::Uuid) -> Option<&'static [u8]> {
    Some(match uuid {
        system::WHAT_IS => b"what-is@ddnet.tw",
        system::IT_IS => b"it-is@ddnet.tw",
        system::I_DONT_KNOW => b"i-dont-know@ddnet.tw",
        system::RCON_TYPE => b"rcon-type@ddnet.tw",
        system::MAP_DETAILS => b"map-details@ddnet.tw",
        system::CAPABILITIES => b"capabilities@ddnet.tw",
        system::CLIENT_VERSION => b"clientver@ddnet.tw",
        system::PING_EX => b"ping@ddnet.tw",
        system::PONG_EX => b"pong@ddnet.tw",
        system::CHECKSUM_REQUEST => b"checksum-request@ddnet.tw",
        system::CHECKSUM_RESPONSE => b"checksum-response@ddnet.tw",
        system::CHECKSUM_ERROR => b"checksum-error@ddnet.tw",
        system::REDIRECT => b"redirect@ddnet.org",
        system::RCON_CMD_GROUP_START => b"rcon-cmd-group-start@ddnet.org",
        system::RCON_CMD_GROUP_END => b"rcon-cmd-group-end@ddnet.org",
        system::MAP_RELOAD => b"map-reload@ddnet.org",
        system::RECONNECT => b"reconnect@ddnet.org",
        system::MAPLIST_ADD => b"sv-maplist-add@ddnet.org",
        system::MAPLIST_GROUP_START => b"sv-maplist-group-start@ddnet.org",
        system::MAPLIST_GROUP_END => b"sv-maplist-group-end@ddnet.org",
        game::SV_MY_OWN_MESSAGE => b"my-own-message@heinrich5991.de",
        game::CL_SHOW_DISTANCE => b"show-distance@netmsg.ddnet.tw",
        game::CL_SHOW_OTHERS => b"showothers@netmsg.ddnet.tw",
        game::CL_CAMERA_INFO => b"camera-info@netmsg.ddnet.org",
        game::SV_TEAMS_STATE => b"teamsstate@netmsg.ddnet.tw",
        game::SV_DDRACE_TIME => b"ddrace-time@netmsg.ddnet.tw",
        game::SV_RECORD => b"record@netmsg.ddnet.tw",
        game::SV_KILL_MSG_TEAM => b"killmsgteam@netmsg.ddnet.tw",
        game::SV_YOUR_VOTE => b"yourvote@netmsg.ddnet.org",
        game::SV_RACE_FINISH => b"racefinish@netmsg.ddnet.org",
        game::SV_COMMAND_INFO => b"commandinfo@netmsg.ddnet.org",
        game::SV_COMMAND_INFO_REMOVE => b"commandinfo-remove@netmsg.ddnet.org",
        game::SV_VOTE_OPTION_GROUP_START => b"sv-vote-option-group-start@netmsg.ddnet.org",
        game::SV_VOTE_OPTION_GROUP_END => b"sv-vote-option-group-end@netmsg.ddnet.org",
        game::SV_COMMAND_INFO_GROUP_START => b"sv-commandinfo-group-start@netmsg.ddnet.org",
        game::SV_COMMAND_INFO_GROUP_END => b"sv-commandinfo-group-end@netmsg.ddnet.org",
        game::SV_CHANGE_INFO_COOLDOWN => b"change-info-cooldown@netmsg.ddnet.org",
        game::SV_MAP_SOUND_GLOBAL => b"map-sound-global@netmsg.ddnet.org",
        snap_obj::MY_OWN_OBJECT => b"my-own-object@heinrich5991.de",
        snap_obj::DDNET_CHARACTER => b"character@netobj.ddnet.tw",
        snap_obj::DDNET_PLAYER => b"player@netobj.ddnet.tw",
        snap_obj::GAME_INFO_EX => b"gameinfo@netobj.ddnet.tw",
        snap_obj::DDRACE_PROJECTILE => b"projectile@netobj.ddnet.tw",
        snap_obj::DDNET_LASER => b"laser@netobj.ddnet.tw",
        snap_obj::DDNET_PROJECTILE => b"ddnet-projectile@netobj.ddnet.tw",
        snap_obj::DDNET_PICKUP => b"pickup@netobj.ddnet.tw",
        snap_obj::DDNET_SPECTATOR_INFO => b"spectator-info@netobj.ddnet.org",
        snap_obj::BIRTHDAY => b"birthday@netevent.ddnet.org",
        snap_obj::FINISH => b"finish@netevent.ddnet.org",
        snap_obj::MY_OWN_EVENT => b"my-own-event@heinrich5991.de",
        snap_obj::SPEC_CHAR => b"spec-char@netobj.ddnet.tw",
        snap_obj::SWITCH_STATE => b"switch-state@netobj.ddnet.tw",
        snap_obj::ENTITY_EX => b"entity-ex@netobj.ddnet.tw",
        snap_obj::MAP_SOUND_WORLD => b"map-sound-world@netevent.ddnet.org",
        _ => return None,
    })
}

fn query_reply(msg: &System<'_>, vital: bool) -> Option<(System<'static>, bool)> {
    match msg {
        System::Ping(_) => Some((System::PingReply(system::PingReply), vital)),
        System::PingEx(ping) => Some((System::PongEx(system::PongEx { id: ping.id }), vital)),
        System::WhatIs(query) => {
            let uuid = query.uuid;
            let response = match extension_name(uuid) {
                Some(name) => System::ItIs(system::ItIs { uuid, name }),
                None => System::IDontKnow(system::IDontKnow { uuid }),
            };
            Some((response, true))
        }
        _ => None,
    }
}

pub struct SocketClient {
    pub socket: Socket,
    pub net: Net<SocketAddr>,
    pub server_pid: PeerId,
    pub skip_disconnect_on_drop: bool,

    is_connected: bool,
}

impl SocketClient {
    pub fn new(io: &Io, addr: SocketAddr) -> anyhow::Result<SocketClient> {
        let mut socket = Socket::new(io).unwrap();
        let mut net = Net::client();
        let (server_pid, res) = net.connect(&mut socket, addr);

        res.map_err(|err| anyhow!(err)).map(|_| SocketClient {
            socket,
            net,
            server_pid,
            skip_disconnect_on_drop: false,
            is_connected: false,
        })
    }
    pub fn run_recv(
        &mut self,
        res: (SocketAddr, Vec<u8>),
        on_event: &mut impl FnMut(&mut Self, ChunkOrEvent<'_, SocketAddr>),
    ) {
        let (addr, data) = res;
        let mut buf2 = Vec::with_capacity(4096);
        let (iter, res) = self.net.feed(
            &mut self.socket,
            &mut Warn(addr, &data),
            addr,
            &data,
            &mut buf2,
        );
        res.unwrap();
        for mut chunk in iter {
            if !self.net.is_receive_chunk_still_valid(&mut chunk) {
                continue;
            }
            if let ChunkOrEvent::Connect(pid) = chunk {
                self.is_connected = true;
                self.net.accept(&mut self.socket, pid).unwrap();
            } else {
                if let ChunkOrEvent::Ready(_) = &chunk {
                    self.is_connected = true;
                }
                on_event(self, chunk);
            }
        }
    }
    pub fn run_once(&mut self, mut on_event: impl FnMut(&mut Self, ChunkOrEvent<'_, SocketAddr>)) {
        if let Some(e) = self.net.tick(&mut self.socket).next() {
            panic!("{e:?}")
        }

        while let Ok(res) = self.socket.try_recv() {
            self.run_recv(res, &mut on_event);
        }
    }
    pub fn disconnect(&mut self, reason: &[u8]) {
        self.net
            .disconnect(&mut self.socket, self.server_pid, reason)
            .map_err(|err| err.to_string())
            .expect("disconnecting failed:");
    }
    fn send(&mut self, chunk: Chunk) {
        self.net.send(&mut self.socket, chunk).unwrap();
    }
    fn send_connless(&mut self, addr: SocketAddr, data: &[u8]) {
        self.net
            .send_connless(&mut self.socket, addr, data)
            .unwrap();
    }
    pub fn flush(&mut self) {
        self.net
            .flush(&mut self.socket, self.server_pid)
            .map_err(|err| err.to_string())
            .expect("flushing failed:");
    }

    fn sends_impl(msg: System, vital: bool, socket_client: &mut SocketClient) {
        let mut buf: ArrayVec<[u8; 2048]> = ArrayVec::new();
        with_packer(&mut buf, |p| msg.encode(p).unwrap());
        socket_client.send(Chunk {
            pid: socket_client.server_pid,
            vital,
            data: &buf,
        })
    }
    pub fn answer_query(&mut self, msg: &System<'_>, vital: bool) -> bool {
        if let Some((reply, vital)) = query_reply(msg, vital) {
            Self::sends_impl(reply, vital, self);
            self.flush();
            return true;
        }
        false
    }

    pub fn sends<'a, S: Into<System<'a>>>(&mut self, msg: S) {
        let msg = msg.into();
        // DDNet rejects NETMSG_INPUT chunks carrying the vital flag.
        let vital = !matches!(&msg, System::Input(_));
        Self::sends_impl(msg, vital, self)
    }
    pub fn sendg<'a, G: Into<Game<'a>>>(&mut self, msg: G) {
        fn inner(msg: Game, socket_client: &mut SocketClient) {
            let mut buf: ArrayVec<[u8; 2048]> = ArrayVec::new();
            with_packer(&mut buf, |p| msg.encode(p).unwrap());
            socket_client.send(Chunk {
                pid: socket_client.server_pid,
                vital: true,
                data: &buf,
            })
        }
        inner(msg.into(), self)
    }
    pub fn sendc<'a, C: Into<Connless<'a>>>(&mut self, addr: SocketAddr, msg: C) {
        fn inner(msg: Connless, addr: SocketAddr, socket_client: &mut SocketClient) {
            let mut buf: ArrayVec<[u8; 2048]> = ArrayVec::new();
            with_packer(&mut buf, |p| msg.encode(p).unwrap());
            socket_client.send_connless(addr, &buf)
        }
        inner(msg.into(), addr, self)
    }
}

impl Drop for SocketClient {
    fn drop(&mut self) {
        if !self.skip_disconnect_on_drop && self.is_connected {
            self.disconnect(b"disconnect");
        }
    }
}

fn hexdump(level: Level, data: &[u8]) {
    if log_enabled!(level) {
        hexdump_iter(data).for_each(|s| log!(level, "{s}"));
    }
}

struct Warn<'a>(SocketAddr, &'a [u8]);

impl<W: std::fmt::Debug> warn::Warn<W> for Warn<'_> {
    fn warn(&mut self, w: W) {
        debug!("{}: {:?}", self.0, w);
        hexdump(Level::Debug, self.1);
    }
}

#[derive(Debug)]
pub enum ClientState {
    WaitingForMapInfo,
    /// Wait especially for map change packet
    /// (for map details package only)
    WaitingForMapChange {
        name: ReducedAsciiString,
        hash: Hash,
    },
    DownloadingMap {
        expected_size: Option<usize>,
        data: BTreeMap<usize, Vec<u8>>,
        name: ReducedAsciiString,
        sha256: Option<Hash>,
    },
    MapReady {
        name: ReducedAsciiString,
        hash: Hash,
    },
    RequestedLegacyServerInfo {
        name: ReducedAsciiString,
        hash: Hash,
        token: u8,
    },
    ReceivedLegacyServerInfo {
        name: ReducedAsciiString,
        hash: Hash,
    },
    SentServerInfo,
    StartInfoSent,
    Ingame,
}

#[derive(Debug, Default)]
pub struct ClientReady {
    pub con: bool,
    pub received_server_info: Option<ServerInfo>,
    pub client_con: bool,
}

pub struct ClientData {
    pub state: ClientState,
    pub ready: ClientReady,
    pub snap_manager: Manager,
    pub latest_input: snap_obj::PlayerInput,
    pub latest_char_input: CharacterInput,

    pub player_info: NetworkCharacterInfo,

    pub latest_inputs: BTreeMap<i32, (CharacterInput, snap_obj::PlayerInput)>,
    pub server_client: ServerClientPlayer,
}

pub struct ProxyClient {
    pub socket: SocketClient,

    pub data: ClientData,
}

impl ProxyClient {
    pub fn new(
        player_info: NetworkCharacterInfo,
        socket: SocketClient,
        id: u64,
        secondary_player: bool,
    ) -> Self {
        ProxyClient {
            socket,

            data: ClientData {
                state: ClientState::WaitingForMapInfo,
                ready: ClientReady {
                    client_con: true,
                    ..Default::default()
                },

                snap_manager: Default::default(),
                latest_input: Default::default(),
                latest_char_input: {
                    let mut inp = CharacterInput::default();

                    // assume dummy first, so snapshots are handled correctly.
                    if secondary_player {
                        inp.state
                            .input_method_flags
                            .set(CharacterInputMethodFlags::DUMMY);
                    }

                    inp
                },

                player_info,

                latest_inputs: Default::default(),
                server_client: ServerClientPlayer {
                    id,
                    input_storage: Default::default(),
                },
            },
        }
    }
}

pub struct WarnPkt<'a, T: std::fmt::Debug>(pub T, pub &'a [u8]);

impl<T: std::fmt::Debug, W: std::fmt::Debug> warn::Warn<W> for WarnPkt<'_, T> {
    fn warn(&mut self, w: W) {
        debug!("{:?}: {:?}", self.0, w);
        hexdump(Level::Debug, self.1);
    }
}

impl ProxyClient {
    pub fn sends<'a, S: Into<System<'a>>>(&mut self, msg: S) {
        self.socket.sends(msg)
    }
    pub fn sendg<'a, G: Into<Game<'a>>>(&mut self, msg: G) {
        self.socket.sendg(msg)
    }
    pub fn flush(&mut self) {
        self.socket.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replies_identify_known_extensions_only() {
        let uuid = system::MAP_DETAILS;
        let msg = System::WhatIs(system::WhatIs { uuid });
        let Some((System::ItIs(reply), true)) = query_reply(&msg, false) else {
            panic!("expected a reliable extension name");
        };
        assert_eq!(reply.uuid, uuid);
        assert_eq!(reply.name, b"map-details@ddnet.tw");

        let uuid = uuid::Uuid::nil();
        let msg = System::WhatIs(system::WhatIs { uuid });
        assert!(
            matches!(query_reply(&msg, true), Some((System::IDontKnow(reply), true)) if reply.uuid == uuid)
        );
    }

    #[test]
    fn ping_replies_echo_id_and_reliability() {
        let id = uuid::Uuid::from_u128(123);
        for vital in [false, true] {
            let msg = System::PingEx(system::PingEx { id });
            assert!(
                matches!(query_reply(&msg, vital), Some((System::PongEx(reply), flag)) if reply.id == id && flag == vital)
            );
            let msg = System::Ping(system::Ping);
            assert!(
                matches!(query_reply(&msg, vital), Some((System::PingReply(_), flag)) if flag == vital)
            );
        }
    }
}
