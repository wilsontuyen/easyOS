import telnetlib, time

tn = telnetlib.Telnet("127.0.0.1", 4445, timeout=5)
# Doi prompt QEMU monitor
time.sleep(0.5)
buf = b""
while b"QEMU" not in buf and b"qemu" not in buf:
    buf += tn.read_very_eager()
    time.sleep(0.1)
print("MONITOR READY:", buf[-200:].decode(errors="ignore"))

def sendkey(key):
    tn.write(b"sendkey " + key.encode() + b"\n")
    time.sleep(0.3)
    out = tn.read_very_eager()
    print("sendkey", key, "->", out.decode(errors="ignore")[-120:])

sendkey("a")
sendkey("enter")
sendkey("lshift")
sendkey("a")
sendkey("lshift")  # release not modeled by sendkey (press only); just observe
sendkey("esc")

time.sleep(0.5)
tn.close()
print("DONE")
