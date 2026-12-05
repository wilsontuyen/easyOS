import socket, json, time

sock = socket.create_connection(("127.0.0.1", 4444), timeout=5)
f = sock.makefile("rwb")

def recv():
    line = f.readline()
    return json.loads(line.decode()) if line.strip() else None

def send(obj):
    f.write((json.dumps(obj) + "\n").encode())
    f.flush()

# QMP handshake
greeting = recv()
print("greeting:", greeting)
send({"execute": "qmp_capabilities"})
print("caps:", recv())

time.sleep(1.0)

# Nhim phim 'a' (xuong, nha)
send({"execute": "input_send_event", "arguments": {
    "data": [{"type": "key", "data": {"down": True, "key": "a"}}]}})
print("keydown a:", recv())
send({"execute": "input_send_event", "arguments": {
    "data": [{"type": "key", "data": {"down": False, "key": "a"}}]}})
print("keyup a:", recv())

time.sleep(0.5)

# Chuot di chuyen va click trai
send({"execute": "input_send_event", "arguments": {
    "data": [{"type": "mouse_move", "data": {"x": 300, "y": 300, "zaxis": 0, "buttons_state": 0}}]}})
print("mousemove:", recv())
time.sleep(0.2)
send({"execute": "input_send_event", "arguments": {
    "data": [{"type": "mouse_button", "data": {"down": True, "button": "left", "x": 300, "y": 300}}]}})
print("mousedown:", recv())
time.sleep(0.2)
send({"execute": "input_send_event", "arguments": {
    "data": [{"type": "mouse_button", "data": {"down": False, "button": "left", "x": 300, "y": 300}}]}})
print("mouseup:", recv())

sock.close()
print("DONE")
