// A private Ethernet gateway for one QEMU process. The Go network poller
// wakes the TCP forwarder for ready host sockets, including loopback peers.
package main

import (
	"context"
	"flag"
	"fmt"
	"log"
	"net"
	"os"

	"github.com/containers/gvisor-tap-vsock/pkg/types"
	"github.com/containers/gvisor-tap-vsock/pkg/virtualnetwork"
)

func main() {
	socket := flag.String("socket", "", "private QEMU stream socket")
	port := flag.Int("forward", 0, "loopback TCP port forwarded to guest port 8080 (0 disables)")
	flag.Parse()
	if *socket == "" || *port < 0 || *port > 65535 {
		flag.Usage()
		os.Exit(2)
	}
	forwards := make(map[string]string)
	if *port != 0 {
		forwards[fmt.Sprintf("127.0.0.1:%d", *port)] = "10.0.2.15:8080"
	}
	gateway, err := virtualnetwork.New(&types.Configuration{
		MTU: 1500, Subnet: "10.0.2.0/24", GatewayIP: "10.0.2.2",
		GatewayMacAddress: "52:55:0a:00:02:02",
		NAT:               map[string]string{"10.0.2.2": "127.0.0.1"},
		Forwards:          forwards, Protocol: types.QemuProtocol,
	})
	if err != nil {
		log.Fatal(err)
	}
	listener, err := net.Listen("unix", *socket)
	if err != nil {
		log.Fatal(err)
	}
	defer listener.Close()
	conn, err := listener.Accept()
	if err != nil {
		log.Fatal(err)
	}
	defer conn.Close()
	if err := gateway.AcceptQemu(context.Background(), conn); err != nil {
		log.Print(err)
	}
}
