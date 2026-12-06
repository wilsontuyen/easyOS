# ADR-006: VirtualBox PCnet driver

The requested VirtualBox network driver targets the existing `Test Easy OS`
configuration, inspected read-only: NAT, cable connected, Am79C973 (PCnet FAST III).
Reference: [AMD Am79C973/975 datasheet](https://www.amd.com/content/dam/amd/en/documents/archived-tech-docs/datasheets/21510.pdf),
especially initialization, BCR20 software style and DMA ownership.

Use PCI configuration mechanism 1, WIO indexed registers, software style 2,
eight RX and eight TX descriptors with dedicated static page-aligned buffers.
Read existing page translations to verify contiguous DMA addresses below 4 GiB.
There are no new mappings, CPU modes, GDT/IDT entries, IRQ routes, syscall changes
or allocator dependencies. PCI INTx and device interrupts remain disabled;
bounded GUI polling reclaims descriptors and limits work per iteration.

Alternatives: E1000 requires a different driver and changing the user's existing
adapter choice; interrupt-driven RX would require interrupt routing and lifecycle
work beyond this driver; new DMA allocation/paging machinery is unnecessary for
the initial bounded buffers. Neither is introduced here.

Acceptance: boot without a NIC; detect/init PCnet with real MAC; transmit DHCP
requests and receive validated replies on QEMU and a temporary VirtualBox NAT VM;
no changes to user VMs; GUI remains responsive. No TCP, DNS or web browser support
is implied by this Ethernet driver.

Status: **RUNTIME-VERIFIED** on QEMU (`-nic user,model=pcnet`) and VirtualBox
(`Other_64`, Legacy BIOS, `Am79C973` NAT, cable hot-plug + DHCP lease `10.0.2.15`).
