package main

// Android is GOOS=android, which also builds the files of linux. The package
// below makes a node work in an app's sandbox, where the kernel denies the
// network interface listing the network monitor needs and the system has no
// resolver file: it reports the outbound addresses as one interface, resolves
// names through Android's own resolver and finds Android's certificate roots.
// It does not build elsewhere, so it is imported from this file alone.
import _ "tailscale.com/feature/androidbin"
