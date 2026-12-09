// The network through netlink (NETLINK_ROUTE dumps), as libc lists it:
// if_nameindex (RTM_GETLINK) and getifaddrs (RTM_GETLINK and RTM_GETADDR)
// see the loopback interface and its 127.0.0.1. Wine's nsiproxy lists
// interfaces with if_nameindex, and crashed on the NULL it gave without.
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <ifaddrs.h>
#include <net/if.h>
#include <netinet/in.h>
#include <stdio.h>
#include <string.h>

#define CHECK(cond) do { if (!(cond)) { printf("FAIL line %d: %s\n", __LINE__, #cond); return 1; } } while (0)

int main(void) {
    struct if_nameindex *ix = if_nameindex();
    CHECK(ix != NULL);
    int names = 0, lo = 0;
    for (struct if_nameindex *i = ix; i->if_index; i++, names++)
        if (strncmp(i->if_name, "lo", 2) == 0)
            lo = i->if_index;
    if_freenameindex(ix);
    CHECK(names > 0 && lo > 0);
    CHECK(if_nametoindex("lo0") == (unsigned)lo || if_nametoindex("lo") == (unsigned)lo);

    struct ifaddrs *list;
    CHECK(getifaddrs(&list) == 0);
    int link = 0, v4lo = 0;
    for (struct ifaddrs *a = list; a; a = a->ifa_next) {
        if (!a->ifa_addr)
            continue;
        if (a->ifa_addr->sa_family == AF_PACKET && strncmp(a->ifa_name, "lo", 2) == 0)
            link = 1;
        if (a->ifa_addr->sa_family == AF_INET) {
            struct sockaddr_in *in = (struct sockaddr_in *)a->ifa_addr;
            if (in->sin_addr.s_addr == htonl(INADDR_LOOPBACK) && (a->ifa_flags & IFF_LOOPBACK))
                v4lo = 1;
        }
    }
    freeifaddrs(list);
    CHECK(link && v4lo);
    puts("netlink ok");
    return 0;
}
