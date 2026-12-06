#[path="../kernel/src/netwire.rs"] mod netwire;
use netwire::*;
const MAC:[u8;6]=[2,0,0,1,2,3];
const XID:u32=0x10203040;
fn reply(kind:u8)->[u8;FRAME_SIZE] {
    let mut b=[0;FRAME_SIZE];dhcp_request(&mut b,MAC,XID,None);
    b[34..38].copy_from_slice(&[0,67,0,68]);
    b[42]=2;b[58..62].copy_from_slice(&[10,0,2,15]);
    b[282..300].copy_from_slice(&[53,1,kind,54,4,10,0,2,2,51,4,0,1,0x51,0x80,255,0,0]);
    b
}
#[test] fn discover_and_request_roundtrip() {
    let mut b=[0;FRAME_SIZE];let n=dhcp_request(&mut b,MAC,XID,Some(([10,0,2,15],[10,0,2,2])));
    assert_eq!(n,342);assert_eq!(checksum(&b[14..34]),0);
    assert_eq!(&b[282..285], &[53,1,3]);
    assert!(b[282..342].windows(6).any(|w|w==[50,4,10,0,2,15]));
    assert!(b[282..342].windows(6).any(|w|w==[54,4,10,0,2,2]));
    let offer=dhcp_reply(&reply(2)[..342],MAC,XID).unwrap();
    assert_eq!(offer.ip,[10,0,2,15]);assert_eq!(offer.server,[10,0,2,2]);assert_eq!(offer.lease,86400);
}
#[test] fn every_truncation_and_bad_option_is_rejected() {
    let mut b=reply(5);
    for len in 0..342 {assert!(dhcp_reply(&b[..len],MAC,XID).is_none(),"{len}");}
    assert!(dhcp_reply(&b[..342],MAC,XID).is_some());
    b[286]=255;assert!(dhcp_reply(&b[..342],MAC,XID).is_none());
}
#[test] fn rejects_wrong_transaction_mac_ip_and_fragments() {
    let b=reply(5);assert!(dhcp_reply(&b,MAC,XID+1).is_none());
    assert!(dhcp_reply(&b,[2;6],XID).is_none());
    for offset in [14,20,23,24,34,36,42,44,70] {
        let mut bad=b;bad[offset]^=1;assert!(dhcp_reply(&bad,MAC,XID).is_none(),"offset {offset}");
    }
}
#[test] fn udp_checksum_checked_when_present() {
    let mut b=reply(5);
    let mut pseudo=vec![0;12];pseudo[..8].copy_from_slice(&b[26..34]);pseudo[9]=17;pseudo[10..12].copy_from_slice(&308u16.to_be_bytes());pseudo.extend_from_slice(&b[34..342]);
    b[40..42].copy_from_slice(&checksum(&pseudo).to_be_bytes());
    assert!(dhcp_reply(&b,MAC,XID).is_some());b[310]^=1;assert!(dhcp_reply(&b,MAC,XID).is_none());
}
#[test] fn arp_only_answers_our_assigned_address() {
    let mut b=[0;42];b[12..22].copy_from_slice(&[8,6,0,1,8,0,6,4,0,1]);b[22..28].copy_from_slice(&[1,2,3,4,5,6]);b[28..32].copy_from_slice(&[10,0,2,2]);b[38..42].copy_from_slice(&[10,0,2,15]);
    let mut out=[0;FRAME_SIZE];assert_eq!(arp_reply(&b,MAC,[10,0,2,15],&mut out),Some(42));
    assert_eq!(&out[..6],&b[22..28]);assert_eq!(&out[20..22],&[0,2]);
    assert!(arp_reply(&b,MAC,[10,0,2,99],&mut out).is_none());
    for len in 0..42 {assert!(arp_reply(&b[..len],MAC,[10,0,2,15],&mut out).is_none());}
}
