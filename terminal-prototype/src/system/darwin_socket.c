// proc_pidfdinfo exposes socket_fdinfo via the platform SDK, not Rust libc.
// Keep the kernel structure layout with the SDK used to build the package.
#include <arpa/inet.h>
#include <libproc.h>
#include <string.h>
#include <sys/proc_info.h>

int wevia_darwin_socket_match(int pid, int fd, uint32_t client, uint16_t cp,
                             uint32_t server, uint16_t sp) {
    struct socket_fdinfo info;
    if (proc_pidfdinfo(pid, fd, PROC_PIDFDSOCKETINFO, &info, sizeof(info)) != sizeof(info))
        return 0;
    const struct socket_info *s = &info.psi;
    if (s->soi_kind != SOCKINFO_TCP ||
        s->soi_proto.pri_tcp.tcpsi_state != (sp == 0 ? TSI_S_LISTEN : TSI_S_ESTABLISHED))
        return 0;
    const struct in_sockinfo *in = &s->soi_proto.pri_tcp.tcpsi_ini;
    if (in->insi_lport != htons(cp) || in->insi_fport != htons(sp))
        return 0;
    if (s->soi_family == AF_INET6 && !(in->insi_vflag & INI_IPV4)) {
        if (!IN6_IS_ADDR_V4MAPPED(&in->insi_laddr.ina_6) ||
            !IN6_IS_ADDR_V4MAPPED(&in->insi_faddr.ina_6))
            return 0;
    } else if (s->soi_family != AF_INET && s->soi_family != AF_INET6) {
        return 0;
    }
    return in->insi_laddr.ina_46.i46a_addr4.s_addr == client &&
           in->insi_faddr.ina_46.i46a_addr4.s_addr == server;
}
