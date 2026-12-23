# Memory pointers (session: ath9k unified driver)

- [task: unify ath9k driver for AR9002 + AR9003](memory/ath9k-unified-driver.md) — restructure `kernel/src/net/wifi/ath9k.rs`: full silicon classification via AR_SREV (AR9280/9285/9287/938x/9485/9462/9565), AR9003 EDMA bringup, NF cal, TX duration, RF-Kill GPIO, AR9003 INI overlays, unit tests; keep AR9285 logic untouched.
- [USB LAN CDC-ECM Realtek support](memory/usb-net-cdc-ecm-realtek.md) — hỗ trợ RTL8152/8153/8156 qua CDC-ECM; tách buf_idx/dev_idx trong UsbNetDevice tránh panic OOB khi dev_idx ≥ 4; quét tất cả cấu hình USB + SET_INTERFACE/packet-filter trước bind.
