# gg kernel installs for BGP (low-level design)

Not rendered on the docs site. For agents and contributors. Unlike
`docs/content`, this file names code. High-level design:
[gg-hld.md](gg-hld.md).

Goal: `rogg-bgpd` with a `service gg { }` block installs its best routes in
the kernel and removes them, through the rib. Done when single-hop eBGP
routes get installed and removed on Linux and FreeBSD.

We build the rib's shape now, so later steps add to it instead of
rewiring: the data flow, the rib API, per-source tables and selection.
Next hop resolution and tracking, redistribution and a second source come
later.

## Data flow

```
BGP Loc-RIB --best route feed--> bgp adapter --RibChange--> rib
                                                             |
                                              selected route changes
                                                             v
                                       installer --KernelRoute--> backend --> kernel
```

- BGP never talks to the rib or the kernel directly. It exposes a feed.
- Every source goes through the rib. The installer only installs what the
  rib selected.

## Layout

```
rogg/src/gg/
  mod.rs            Gg task and handle, RouteProtocol, NextHop, config
  rib.rs            Rib: per-source routes, selection, FIB state per prefix
  rib_bgp.rs        adapter: BGP best route feed -> rib changes
  kernel.rs         KernelRoute, Backend trait, errors, installer
  kernel_linux.rs   netlink, over libc
  kernel_bsd.rs     routing socket, over libc
  kernel_memory.rs  in-memory (MemoryBackend), for tests and dry runs
```

- Flat, like `src/net`. Split a part into a folder when it outgrows one
  file.

- New cargo feature `gg`, like `bgp`. `rogg-bgpd` enables both. `gg/rib_bgp.rs`
  needs both features.
- The `rogg::bgp` module has no gg code: it only exposes the feed. The
  `rogg-bgpd` binary embeds gg and connects the two.

## Shared types

```rust
/// Source of a route. Sets its kernel protocol ID.
pub enum RouteProtocol {
    Bgp, // Linux RTPROT_BGP (186), FreeBSD RTF_PROTO1
}

pub enum NextHop {
    Gateway(IpAddr),
    /// IPv6 link-local gateway, which needs an interface.
    GatewayDev(Ipv6Addr, u32), // ifindex
}
```

Later sources add a `RouteProtocol` variant each, with their standard ID
(e.g. OSPF 188).

## Rib

```rust
pub struct RibRoute {
    pub prefix: IpNetwork,
    pub protocol: RouteProtocol,
    pub distance: u8, // admin distance
    pub metric: u32,
    pub next_hop: NextHop,
}

pub enum RibChange {
    Set(RibRoute),
    Remove(IpNetwork),
}

pub enum FibState {
    NotInstalled,
    Installed(KernelRoute),
    Failed(KernelRoute, KernelError),
}

struct RibEntry {
    routes: Vec<RibRoute>, // best first, at most one per RouteProtocol
    fib: FibState,
}

pub struct Rib {
    v4: PrefixMap<Ipv4Net, RibEntry>,
    v6: PrefixMap<Ipv6Net, RibEntry>,
}

impl Rib {
    /// Applies a source's changes. Returns prefixes whose selected route changed.
    pub fn apply(&mut self, protocol: RouteProtocol, changes: Vec<RibChange>) -> Vec<IpNetwork>;
    /// Removes all routes of a source, e.g. when it disconnects.
    pub fn remove_protocol(&mut self, protocol: RouteProtocol) -> Vec<IpNetwork>;
    pub fn selected(&self, prefix: &IpNetwork) -> Option<&RibRoute>;
    pub fn set_fib(&mut self, prefix: &IpNetwork, state: FibState);
}
```

- One table holds every source's route per prefix. A source gives at most
  one route per prefix: its own best.
- Selection: lowest distance, then lowest metric, then `RouteProtocol` order
  as a tie-break. `routes` is kept in that order, so the selected route is
  `routes.first()`. Re-sorted only for the prefixes a change touches.
- `PrefixMap` (`rogg::net::prefix`) is a trie, so next hop resolution can
  do longest prefix match on the rib later.
- `fib` is what the kernel has for the prefix. It feeds `ggsh show rib`
  later (installed or failed, and why).
- An entry with no routes and `NotInstalled` is dropped.
- The rib knows nothing about backends. It is plain data, unit tested on
  its own.

## gg task and handle

```rust
pub struct GgHandle { /* mpsc sender */ }

impl GgHandle {
    pub fn update(&self, protocol: RouteProtocol, changes: Vec<RibChange>);
    pub fn remove_protocol(&self, protocol: RouteProtocol);
    pub async fn shutdown(&self);
}

struct Gg<B: Backend> {
    rib: Rib,
    backend: B,
    dirty: HashSet<IpNetwork>, // selected changed, kernel not written yet
}
```

- `GgHandle` is the southbound API. `rogg-ggd` will serve the same calls
  over gRPC.
- `Gg` runs as its own task, never in the BGP server loop.
- Loop: drain the channel, applying each message to the rib and adding the
  returned prefixes to `dirty`. Then write up to about 1000 dirty prefixes
  and drain again. A flapping prefix costs one kernel write per chunk, not
  one per change.
- Write, per dirty prefix, comparing `rib.selected()` with its `fib`:
  - selected, not installed: add
  - selected, installed, same metric: add (replace)
  - selected, installed, other metric: delete old, then add new. On Linux
    replace doesn't move a route between priorities.
  - nothing selected, installed: delete
  - then `set_fib()` with the outcome
- `RibRoute` -> `KernelRoute`: prefix, next hop, protocol, metric = distance.
- Errors per route:
  - `Unreachable`, `Exists`: `FibState::Failed`, count, log at debug. No
    retry until the route changes. Next hop resolution brings retries.
  - `NotFound` on delete: success.
  - `Permission` on startup: `rogg-bgpd` exits with a clear error, since
    the config asked for gg.
- Metrics: `gg_routes_installed`, `gg_install_failures_total{reason}`.
  Nothing in ggsh yet.

## Kernel backend

The backend is the thin layer that hides Linux and FreeBSD from the rest
of gg. Above it, gg deals only in `KernelRoute` and `KernelError`. Below
it, each backend handles its own OS: message formats, flags, error codes
and quirks. Nothing OS-specific leaks above it.

Both backends use the `libc` crate directly, with no netlink or routing
socket crate.

```rust
pub struct KernelRoute {
    pub prefix: IpNetwork,
    pub next_hop: NextHop,
    pub protocol: RouteProtocol,
    pub metric: u32, // admin distance
}

pub enum KernelError {
    Unreachable,     // ENETUNREACH: gateway not on a connected subnet
    Exists,          // EEXIST: someone else's route is in the way (FreeBSD)
    NotFound,        // ESRCH/ENOENT on delete: treat as success
    Permission,      // EPERM: no CAP_NET_ADMIN / not root
    Io(io::Error),
}

pub trait Backend: Send + 'static {
    async fn add(&mut self, routes: &[KernelRoute]) -> Vec<Result<(), KernelError>>;
    async fn delete(&mut self, routes: &[KernelRoute]) -> Vec<Result<(), KernelError>>;
    /// Routes in the main table with our protocol IDs.
    async fn dump_ours(&mut self) -> Result<Vec<KernelRoute>, KernelError>;
}
```

- Batch calls: one result per route, in order. Linux sends the batch with
  one ACK per message and reads the ACKs back. Routes are never written
  one syscall round trip at a time.
- Main table only (254 on Linux, FIB 0 on FreeBSD).
- Each backend maps `RouteProtocol` to its own marking. `dump_ours()`
  filters by it.
- Linux: `RTM_NEWROUTE` with `NLM_F_CREATE | NLM_F_REPLACE`, protocol 186
  (`RTPROT_BGP`), priority = metric. Replace only matches our own route:
  the kernel keys on (table, prefix, tos, priority), and our metric is ours.
  A `NETLINK_ROUTE` socket, our own attribute encode/decode, ACK and
  multi-part dump parsing. libc lacks a few items from `linux/rtnetlink.h`
  (`RTPROT_BGP`, `rtmsg`, `ifaddrmsg`): define them in `kernel_linux.rs`.
  Unit tests cover encode and decode at the byte level.
- FreeBSD: `PF_ROUTE` socket, `RTM_ADD` / `RTM_CHANGE` / `RTM_DELETE`, our
  routes marked with `RTF_PROTO1` (open: check what BIRD and FRR use, with
  the bgp-impl skill). FreeBSD has no route metric, so a prefix holds one
  route. If someone else's route is there, `RTM_ADD` gets `EEXIST`: we
  report `Exists` and never replace or change it. `RTM_CHANGE` only on
  prefixes we installed. Dump with `sysctl NET_RT_DUMP`, filtered by
  `RTF_PROTO1`.
- Memory (`MemoryBackend`): a `BTreeMap` of routes, with a way to inject
  errors per prefix, and a shared handle to read the state. For tests, dry
  runs and platforms without a backend.
- OS code sits behind `cfg(target_os)`, like `src/net/{linux,bsd}.rs`.

## BGP best route feed

BGP sends best route changes out of the server loop:

```rust
pub enum BestRouteChange {
    Set(BestRoute),
    Remove(IpNetwork),
}

pub struct BestRoute {
    pub prefix: IpNetwork,
    pub next_hop: NextHopAddr,
    pub ebgp: bool,
    /// Interface of the session the path came from, for link-local next hops.
    pub ifindex: Option<u32>,
}
```

- Enabled with a method on `BgpServer` before `start()`, which returns
  `mpsc::UnboundedReceiver<Vec<BestRouteChange>>`. When it isn't enabled,
  there is no cost.
- Hook: at the top of `BgpServer::propagate_routes` (server/propagate.rs),
  the single place every Loc-RIB change goes through. For each key in
  `delta.best_changed`:
  - only `RouteKey::Prefix` with unicast SAFI (no BGP-LS, no tunnel SAFI)
  - `loc_rib.get_best_path(key)` -> `Set`, none -> `Remove`
  - `RouteSource::Local` best path -> `Remove` (we don't install our own
    originated routes)
- One `Vec` per `propagate_routes` call. The send is cheap and never blocks
  the server loop. The channel is unbounded, but gg drains it right away
  into the rib, so memory stays bounded by the number of prefixes.
- `ifindex`: if the peer was configured with `interface`, use that
  interface's index. Otherwise, use the scope ID of the session's
  link-local address, or else `None`.
- On start the Loc-RIB is empty, so in-process there is nothing to
  resync. Resync after a gg restart comes with `rogg-ggd`.

## BGP adapter

`gg/rib_bgp.rs` forwards the feed to `GgHandle::update(RouteProtocol::Bgp, ..)`:

- `BestRoute` -> `RibRoute`: distance 20 for eBGP, 200 for iBGP; metric 0.
- Next hop: `Ipv4`/`Ipv6` -> `Gateway`. `Ipv6WithLinkLocal(global, ll)` ->
  `GatewayDev(ll, ifindex)` when `ifindex` is known, else
  `Gateway(global)`.
- `rogg-bgpd` spawns it next to the gg task.

## Config

- `service gg { }`: an empty block turns gg on. No settings yet.
- `conf::language` accepts `gg` as a service name. `conf::fs` round-trips
  it: the printer must write back what the parser reads.
- `--gg <socket>` comes with `rogg-ggd`, not here.

## Shutdown and startup

- Startup, before the first install: `dump_ours()`, then delete them all.
  These are leftovers from a crash. Two `rogg-bgpd` with gg on one host
  would delete each other's routes. That is not supported.
- Clean shutdown in `rogg-bgpd`: `bgp.shutdown()`, then
  `GgHandle::shutdown()`, which deletes every installed route and waits up
  to a timeout.
- Graceful restart: we must keep the F bit clear in our OPEN, since our
  routes don't survive a restart. Today `peer/messages.rs` always sends
  R=0 and F=0 for GR and LLGR. Keep it that way, and keep a test for it.

## Tests

- Rib unit tests, table-driven, no backend: each row is a list of
  `(protocol, changes)` and the expected selected routes and returned
  prefixes. Selection across sources uses a second `RouteProtocol` variant
  under `cfg(test)`: lower distance wins, metric breaks ties, removing the
  winner selects the next, `remove_protocol`.
- Gg unit tests over `MemoryBackend`: rib changes in, expected kernel state
  and `FibState` out: add, replace next hop, eBGP <-> iBGP flip, remove,
  unreachable, exists, a coalesced flap.
- Integration `rogg/tests/gg_install.rs`: an in-process server with
  `MemoryBackend` and `FakePeer`: an eBGP route is installed with metric 20,
  withdrawn and deleted; an iBGP route goes to metric 200, or fails as
  unreachable while other routes stay installed; peer down deletes its
  routes; shutdown deletes everything; startup cleans leftovers.
- Real kernel: `systests/linux.sh` (root): bgpd with `service gg`, a peer
  announces, check `ip route show proto bgp`, withdraw, check it's gone,
  stop bgpd, check it's clean. FreeBSD: the same in `make test-freebsd`
  (open: does it run as root).
- Config: parse and print `service gg { }`.

## Out of scope

Kernel mirror, next hop resolution and tracking, retries, redistribution,
a second real source (static, OSPF), `rogg-ggd` and `--gg`, ECMP, kernel
next hop objects, VRFs and other tables, keeping routes across a restart.

## Open

- FreeBSD marking flag for our routes.
- Root in the FreeBSD CI VM for a real routing socket test.
