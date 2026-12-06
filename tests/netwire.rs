#[path="../kernel/src/discovery.rs"] mod discovery;
static NAME_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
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
fn icmp_request(ip:[u8;4])->[u8;FRAME_SIZE]{
    let mut b=[0u8;FRAME_SIZE];b[6..12].copy_from_slice(&[0xaa,0xbb,0xcc,0xdd,0xee,0xff]);
    b[12..14].copy_from_slice(&0x800u16.to_be_bytes());
    let h=&mut b[14..34];h[0]=0x45;h[2..4].copy_from_slice(&28u16.to_be_bytes());h[8]=64;h[9]=1;
    h[12..16].copy_from_slice(&[10,0,2,2]);h[16..20].copy_from_slice(&ip);
    let c=checksum(&h[..20]);h[10..12].copy_from_slice(&c.to_be_bytes());
    let icmp=&mut b[34..42];icmp[0]=8;icmp[4..6].copy_from_slice(&0x1234u16.to_be_bytes());icmp[6..8].copy_from_slice(&1u16.to_be_bytes());
    let c=checksum(&icmp[..8]);icmp[2..4].copy_from_slice(&c.to_be_bytes());b
}
#[test] fn icmp_echo_is_answered(){
    let ip=[10,0,2,15];let frame=icmp_request(ip);let mut out=[0u8;FRAME_SIZE];
    let n=icmp_echo_reply(&frame,MAC,ip,&mut out).unwrap();assert_eq!(n,14+28);
    assert_eq!(&out[0..6],&[0xaa,0xbb,0xcc,0xdd,0xee,0xff]);assert_eq!(&out[6..12],&MAC);assert_eq!(&out[26..30],&ip);
    assert_eq!(&out[30..34],&[10,0,2,2]);assert_eq!(out[34],0);
    assert_eq!(checksum(&out[14..34]),0);assert_eq!(checksum(&out[34..42]),0);
    assert_eq!(&out[38..40],&0x1234u16.to_be_bytes());
    assert!(icmp_echo_reply(&frame,MAC,[10,0,2,99],&mut out).is_none());
}

fn query(name: &[u8;16], typ: u16) -> [u8;FRAME_SIZE] {
    let mut b=[0u8;FRAME_SIZE];let mut q=[0u8;50];
    q[..2].copy_from_slice(&0x4553u16.to_be_bytes());q[5]=1;q[12]=32;
    for i in 0..16 {q[13+2*i]=b'A'+(name[i]>>4);q[14+2*i]=b'A'+(name[i]&15);}
    q[46..48].copy_from_slice(&typ.to_be_bytes());q[49]=1;
    discovery::packet(&mut b,[0xaa;6],[10,0,2,2],[255;6],[10,0,2,15],137,137,&q);b
}
#[test] fn nbns_answers_real_wire_name() {
    let _guard=NAME_TEST_LOCK.lock().unwrap();
    let mut name=[b' ';16];name[..7].copy_from_slice(b"EASY-OS");name[15]=0;
    let frame=query(&name,0x20);let mut out=[0u8;FRAME_SIZE];
    let n=nbns_reply(&frame,MAC,[10,0,2,15],&mut out).unwrap();
    let (_,src,dst,b)=discovery::udp(&out[..n]).unwrap();assert_eq!((src,dst),(137,137));
    assert_eq!(&b[4..8],&[0,0,0,1]);assert_eq!(&b[46..50],&[0,32,0,1]);
    assert_eq!(&b[58..62],&[10,0,2,15]);
    name[0]=b'X';assert!(nbns_reply(&query(&name,0x20),MAC,[10,0,2,15],&mut out).is_none());
    for end in 0..92 {assert!(nbns_reply(&frame[..end],MAC,[10,0,2,15],&mut out).is_none());}
}
#[test] fn node_status_roundtrip_and_truncation() {
    let _guard=NAME_TEST_LOCK.lock().unwrap();
    let mut frame=[0;FRAME_SIZE];let mut out=[0;FRAME_SIZE];
    let n=discovery::nbstat_query(&mut frame,[0xaa;6],[10,0,2,2],MAC,[10,0,2,15]);
    let m=nbstat_reply(&frame[..n],MAC,[10,0,2,15],&mut out).unwrap();
    let (name,ip)=discovery::node_status(&out[..m]).unwrap();
    assert_eq!(&name[..7],b"EASY-OS");assert_eq!(ip,[10,0,2,15]);
    for end in 0..m {assert!(discovery::node_status(&out[..end]).is_none(),"{end}");}
    out[42]=0;assert!(discovery::node_status(&out[..m]).is_none());
}
#[test] fn windows_discovery_filters_and_checks_lengths() {
    let mut b=[0;FRAME_SIZE];let n=discovery::wsd_probe(&mut b,MAC,[10,0,2,15],1);
    assert_eq!(&b[..6],&[1,0,0x5e,0x7f,0xff,0xfa]);
    assert!(discovery::udp(&b[..n]).unwrap().3.windows(10).any(|w|w==b"p:Computer"));
    let xml=format!("<a:Action>http://schemas.xmlsoap.org/ws/2005/04/discovery/ProbeMatches</a:Action><a:RelatesTo>{}</a:RelatesTo><d:Types xmlns:p=\"http://schemas.microsoft.com/windows/pub/2005/07\">p:Computer</d:Types>",discovery::PROBE_ID);
    let n=discovery::packet(&mut b,[0xaa;6],[192,168,10,100],MAC,[10,0,2,15],3702,3702,xml.as_bytes());
    let (name,ip)=discovery::windows_host(&b[..n],1).unwrap();assert_eq!(ip,[192,168,10,100]);
    assert!(discovery::windows_host(&b[..n],2).is_none());
    assert_eq!(&name[..14],b"192.168.10.100");
    for end in 0..n {assert!(discovery::windows_host(&b[..end],1).is_none());}
    b[42]=255;assert!(discovery::windows_host(&b[..n],1).is_none());
}
#[test] fn display_name_is_bracketed_and_allows_32_with_spaces(){
    let _guard=NAME_TEST_LOCK.lock().unwrap();
    // Run all mutable-name assertions here; other tests use the default name.
    let mut buf=[0u8;40];let n=write_display_name(&mut buf);assert_eq!(&buf[..n],b"[Easy OS]");
    assert!(set_computer_name("").is_err());assert!(set_computer_name(&"x".repeat(33)).is_err());
    let name="My PC with spaces 12345678901234";assert_eq!(name.len(),32);
    set_computer_name(name).unwrap();let n=write_display_name(&mut buf);
    assert_eq!(&buf[..n],format!("[{name}]").as_bytes());
    set_computer_name("Easy OS").unwrap();
}

#[test] fn dhcp_subnet_drives_bounded_unicast_discovery() {
    let mut b=reply(5);
    let options=[53,1,5,54,4,10,0,2,2,51,4,0,1,0x51,0x80,1,4,255,255,255,0,255];
    b[282..282+options.len()].copy_from_slice(&options);
    assert_eq!(dhcp_reply(&b,MAC,XID).unwrap().mask,[255,255,255,0]);
    let ip=[192,168,10,171];let mask=[255,255,255,0];
    assert_eq!(discovery::broadcast(ip,mask),Some([192,168,10,255]));
    assert!(discovery::broadcast(ip,[255,0,255,0]).is_none());
    assert!(discovery::scan_target(ip,mask,170).is_none());
    assert!(discovery::scan_target(ip,mask,254).is_none());
    let mut q=[0;FRAME_SIZE];let mut r=[0;FRAME_SIZE];let peer=[192,168,10,71];
    let n=discovery::arp_request(&mut q,MAC,ip,peer);
    let n=arp_reply(&q[..n],[2,3,4,5,6,7],peer,&mut r).unwrap();
    assert_eq!(discovery::arp_neighbor(&r[..n],MAC,ip,mask),Some(([2,3,4,5,6,7],peer)));
    for len in 0..n { assert!(discovery::arp_neighbor(&r[..len],MAC,ip,mask).is_none()); }
    r[28]=10;assert!(discovery::arp_neighbor(&r[..n],MAC,ip,mask).is_none());
}
