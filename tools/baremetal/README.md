# Firmware regression

Run `tools/baremetal/check-remote.sh` on a KVM-capable host with QEMU and OVMF. It builds disposable EFI images, boots the SMP probe with TCG and KVM, reads a file from the ESP, exercises NVMe and AHCI scratch disks, and checks ARP and TCP with e1000e and igb devices.
