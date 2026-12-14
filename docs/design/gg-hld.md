# gg (high-level design)

Not rendered on the docs site. Low-level designs sit next to it, e.g.
[gg-kernel-install-lld.md](gg-kernel-install-lld.md).

Draft. gg is the layer between rogg's routing daemons and the kernel. This
page is the long-term design. We build it in small steps.

## Problem

- BGP selects best paths, but nothing installs them in the kernel. rogg can
  advertise routes but can't forward with them.
- Each protocol would otherwise read interfaces and write routes on its own.
  BGP already reads interfaces once per session, and OSPF and BFD will need
  link and address events.
- Several protocols can offer a route for the same prefix. Something has to
  pick one, and resolve next hops the kernel can't reach directly.

## Vision

```
          ggsh       gNMI / OpenConfig      lgd, your apps
            |                |                    |
 ===================== northbound: gRPC ======================
            |                |                    |
            v                v                    v
 +-----------------------------------------------------------+
 |  protocol daemons                                         |
 |   rogg-bgpd   rogg-ospfd   rogg-bfdd   rogg-staticd       |
 +-----------------------------------------------------------+
        |  routes               ^  interfaces, next hops,
        |                       |  selected routes
 ================== southbound: gRPC ==========================
        v                       |
 +-----------------------------------------------------------+
 |  gg (rogg-ggd)                                            |
 |   rib:    selection, next hop resolution,                 |
 |           next hop tracking, redistribution               |
 |   kernel: mirror of links, addresses, routes              |
 |           interface config (addr, vlan, bond, vrf)        |
 +-----------------------------------------------------------+
        |
 ======================= backend ==============================
        v
   Linux (netlink) | FreeBSD (routing socket) | memory (tests) | your own
        |
        v
  kernel FIB --- switchdev driver ---> ASIC
```

- **Northbound:** management. ggsh, gNMI, a looking glass and other tools
  talk gRPC to each daemon directly: `show bgp` to bgpd, `show rib` to
  ggd. Stable and versioned, for any language.
- **Southbound:** gRPC, daemons to gg. Routes down, and interfaces, next
  hops and selected routes up. Internal: all daemons come from one release,
  so it can change with any release.
- **Backend:** gg to the kernel, through a pluggable backend.
  gg is the only thing that talks to the kernel. Linux (netlink) and
  FreeBSD (routing socket) are both fully supported: interfaces, addresses
  and routes, read and write.
- The kernel stays the source of truth, so `ip route` keeps working. On a
  switch, a switchdev driver mirrors it into hardware.

## Composable

Every piece runs on its own, and pieces combine without changing:

- `rogg-bgpd --config rogg.conf`, as today. ggsh talks to it. The
  `rogg-bgpd` binary always contains gg. Without `--gg`, bgpd runs gg
  itself. With `--gg <socket>`, it uses `rogg-ggd` instead.
- The library: BGP, gg, or both, in your own program.
- rogg OS: `rogg-ggd` runs next to the protocol daemons. It is only the
  southbound interface to the kernel: no config ownership, no management
  front door. All daemons share `rogg.conf`, each reading its own `service`
  block. ggsh talks to each one directly: `show bgp` to bgpd, `show rib` to ggd.
  bgpd is started with `--gg <socket>`.

## Parts

gg has two parts, one process:

- **kernel**: a mirror of links, addresses and routes, kept current from
  kernel events, and all writes to the kernel.
- **rib**: a table per source, selection by admin distance, next hop
  resolution and tracking, redistribution.

A protocol that only needs interfaces, such as BFD or a BGP route server,
uses the kernel part without route selection.

gg is configured with a `service gg { ... }` block in `rogg.conf`.
In the library it is `rogg::gg`, with `rogg::gg::rib` and `rogg::gg::kernel`.

## gg API

The same API in two forms:

- **Rust**: when gg runs inside a daemon or your own program.
- **gRPC**: when gg runs as `rogg-ggd`, over a Unix socket. Third-party
  daemons can speak it too.

## Route model

- A route has a prefix, source, admin distance, metric and a next hop.
- A next hop is a gateway, an interface, both, a blackhole, or an address
  still to resolve.

## Kernel rules

- Each source installs with its standard kernel protocol ID (BGP 186), so
  `ip route` shows `proto bgp`.
- The kernel metric is the admin distance. Our routes sit next to routes
  others add, and never replace them.
- We never change or delete routes with other protocol IDs.

## rogg-bgpd

BGP is a client of gg, like every protocol daemon:

- To gg: its best routes.
- From gg: interfaces, next hop reachability, routes to redistribute.
- BGP never touches the kernel itself.

Without `--gg`, `rogg-bgpd` runs gg itself. Without a `service gg` block,
BGP works as today, for route servers and reflectors.

## Steps

1. Backends: Linux (netlink), FreeBSD (routing socket), in-memory for tests.
2. BGP best route stream.
3. The rib's shape: per-source tables and selection by admin distance,
   with BGP as its only source.
4. gg installs the rib's selected routes, run inside `rogg-bgpd`.
   Single-hop eBGP works here.
5. Kernel mirror: interfaces, addresses, connected and kernel routes.
6. Next hop resolution: iBGP and multihop eBGP.
7. Restart and stream resync.
8. `ggsh show rib` and `show interfaces`.
9. Next hop tracking in BGP.

Later, when needed: `rogg-ggd`, a second source (static, OSPF), ECMP,
kernel next hop objects, VRFs, redistribution, interface config.
