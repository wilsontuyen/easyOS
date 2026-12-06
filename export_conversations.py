import os
import json
import re
import datetime
import argparse
import sys

# ---------------------------------------------------------------------------
# Mapping du'an -> thu muc luu chat log
# ---------------------------------------------------------------------------
PROJECT_DIRS = {
    "my_rust_os": r"D:\Data\AI Code\my_rust_os\conversations",
    "easy_os": r"D:\Data\AI Code\my_rust_os\conversations",
    "easyos": r"D:\Data\AI Code\my_rust_os\conversations",
    "remote_desktop": r"D:\Data\AI Code\remote_desktop\conversations",
    "remotedesktop": r"D:\Data\AI Code\remote_desktop\conversations",
    "rd": r"D:\Data\AI Code\remote_desktop\conversations",
    "p2p_website": r"D:\Data\AI Code\p2p_website\conversations",
    "p2pwebsite": r"D:\Data\AI Code\p2p_website\conversations",
    "p2p": r"D:\Data\AI Code\p2p_website\conversations",
}

# Ten hien thi cho tung du'an
PROJECT_LABELS = {
    "my_rust_os": "Easy OS (my_rust_os)",
    "easy_os": "Easy OS (my_rust_os)",
    "easyos": "Easy OS (my_rust_os)",
    "remote_desktop": "Remote Desktop",
    "remotedesktop": "Remote Desktop",
    "rd": "Remote Desktop",
    "p2p_website": "P2P Website",
    "p2pwebsite": "P2P Website",
    "p2p": "P2P Website",
}

# Thu muc chua cac brain (nguon log)
BRAIN_DIRS = [
    r"C:\Users\Tuyen\.gemini\antigravity-ide\brain",
    r"C:\Users\Tuyen\.gemini\antigravity\brain",
]

# ---------------------------------------------------------------------------
def sanitize_filename(name):
    name = re.sub(r'[\\/*?:"<>|]', "", name).strip()
    return re.sub(r'\s+', "_", name)


def get_readable_text(log_path, dest_path):
    try:
        with open(log_path, "r", encoding="utf-8") as f:
            lines = f.readlines()

        with open(dest_path, "w", encoding="utf-8") as out:
            for line in lines:
                try:
                    data = json.loads(line.strip())
                    source = data.get("source", "")
                    content = data.get("content", "")
                    tool_calls = data.get("tool_calls", [])

                    if (source in ("USER_EXPLICIT", "USER") or data.get("type") == "USER_INPUT") and content:
                        req_match = re.search(r"<USER_REQUEST>\s*(.*?)\s*</USER_REQUEST>", content, re.DOTALL | re.IGNORECASE)
                        if req_match:
                            user_text = req_match.group(1).strip()
                        else:
                            user_text = content.strip()
                        out.write(f"========== USER ==========\n{user_text}\n\n")

                    elif source == "MODEL":
                        if content:
                            out.write(f"========== MODEL ==========\n{content.strip()}\n\n")
                        if tool_calls:
                            for tc in tool_calls:
                                tc_name = tc.get("name") or tc.get("tool_name") or "tool"
                                out.write(f"[Action: {tc_name}]\n")
                                args = tc.get("args") or tc.get("arguments") or {}
                                if isinstance(args, str):
                                    try:
                                        args = json.loads(args)
                                    except Exception:
                                        args = {"raw": args}
                                if isinstance(args, dict):
                                    for k, v in args.items():
                                        if len(str(v)) < 200:
                                            out.write(f"  {k}: {v}\n")
                                        else:
                                            out.write(f"  {k}: {str(v)[:200]}...\n")
                            out.write("\n")
                except json.JSONDecodeError:
                    continue
    except Exception as e:
        print(f"Error formatting {log_path}: {e}")


def find_log_file(brain_dir, conv_dir):
    logs_dir = os.path.join(brain_dir, conv_dir, ".system_generated", "logs")
    for fname in ("transcript_full.jsonl", "transcript.jsonl", "overview.txt"):
        candidate = os.path.join(logs_dir, fname)
        if os.path.exists(candidate) and os.path.getsize(candidate) > 0:
            return candidate
    return None


def parse_iso_datetime(created_at):
    if not created_at:
        return None
    try:
        clean = created_at.strip()
        if clean.endswith("Z"):
            clean = clean[:-1] + "+00:00"
        dt = datetime.datetime.fromisoformat(clean)
        if dt.tzinfo is not None:
            tz_vn = datetime.timezone(datetime.timedelta(hours=7))
            dt = dt.astimezone(tz_vn)
        else:
            dt = dt + datetime.timedelta(hours=7)
        return dt.strftime("%Y-%m-%d_%H%M%S")
    except Exception:
        try:
            dt = datetime.datetime.strptime(created_at[:19], "%Y-%m-%dT%H:%M:%S")
            dt = dt + datetime.timedelta(hours=7)
            return dt.strftime("%Y-%m-%d_%H%M%S")
        except Exception:
            return None


def process_conversation(brain_dir, conv_dir):
    log_path = find_log_file(brain_dir, conv_dir)
    if not log_path:
        return False

    first_user_data = None
    first_data = None
    with open(log_path, "r", encoding="utf-8") as f:
        for line in f:
            line = line.strip()
            if not line:
                continue
            try:
                d = json.loads(line)
            except Exception:
                continue
            if first_data is None:
                first_data = d
            if (d.get("source") in ("USER_EXPLICIT", "USER") or d.get("type") == "USER_INPUT") and d.get("content"):
                first_user_data = d
                break

    data = first_user_data or first_data
    if not data:
        return False

    created_at = data.get("created_at", "") or (first_data.get("created_at", "") if first_data else "")
    content = data.get("content", "")

    date_str = parse_iso_datetime(created_at) or "UNKNOWN_DATE"

    match = re.search(r"<USER_REQUEST>\s*(.*?)\s*</USER_REQUEST>", content, re.IGNORECASE | re.DOTALL)
    raw_title = match.group(1).strip() if match else content.strip()
    lines = [ln.strip() for ln in raw_title.splitlines() if ln.strip()]
    title = lines[0] if lines else ""

    title = title[:40]
    title = sanitize_filename(title)
    if not title:
        title = conv_dir

    filename = f"{date_str}_{title}.txt"
    dest_path = os.path.join(output_dir, filename)

    get_readable_text(log_path, dest_path)
    return True


def update_readme():
    files = [f for f in os.listdir(output_dir) if f.endswith(".txt")]
    files.sort()

    readme_path = os.path.join(output_dir, "README.md")
    project_label = PROJECT_LABELS.get(project_key, project_key)
    with open(readme_path, "w", encoding="utf-8") as out:
        out.write(f"# Lich su tro chuong - Du an {project_label}\n\n")
        out.write("Thu muc nay chua lich su tat ca cac cuoc hoi thoai giua toi va ban tu truoc den nay, duoc xuat tu dong dang tep van ban (`.txt`) de luu tru trong kho ma nguon.\n\n")
        out.write("## Danh sach cac cuoc hoi thoai\n\n")
        out.write("| STT | Thoi gian | Ye cau ban dau | Tep chi tiet |\n")
        out.write("| --- | --- | --- | --- |\n")

        for idx, fname in enumerate(files, 1):
            fpath = os.path.join(output_dir, fname)
            m = re.match(r"^(\d{4}-\d{2}-\d{2})_(\d{2})(\d{2})(\d{2})_", fname)
            if m:
                dt_str = f"{m.group(1)} {m.group(2)}:{m.group(3)}:{m.group(4)}"
            else:
                dt_str = ""

            initial_req = ""
            try:
                with open(fpath, "r", encoding="utf-8", errors="ignore") as f:
                    for line in f:
                        line = line.strip()
                        if line.startswith("========== USER =========="):
                            continue
                        if line and not line.startswith("=="):
                            initial_req = line
                            break
            except Exception:
                pass
            if len(initial_req) > 80:
                initial_req = initial_req[:77] + "..."
            initial_req = initial_req.replace("|", "\\|")
            out.write(f"| {idx} | {dt_str} | {initial_req} | [{fname}]({fname}) |\n")
    print(f"Updated {readme_path} with {len(files)} entries.")


def detect_project(args):
    """Xac dinh du'an dang lam viec.
    Uu tien: --project > thu muc lam viec hien tai > bien truong duong an > mac dinh.
    """
    if args.project:
        key = args.project.strip().lower()
        if key in PROJECT_DIRS:
            return key
        print(f"Khong nhan duan '{args.project}'. Cac duan ho tro: {', '.join(PROJECT_DIRS.keys())}")
        sys.exit(1)

    cwd = os.getcwd().lower()
    for key in PROJECT_DIRS:
        if key in cwd:
            return key

    # Mac dinh neu khong xac dinh duoc: luu vao my_rust_os
    return "my_rust_os"


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description="Xuat chat log tu brain ra tep txt theo du'an.")
    parser.add_argument("target_conv", nargs="?", help="Ma cuoc hoi thoai can xuat (neu bo trong se xuat tat ca).")
    parser.add_argument("--project", "-p", choices=list(PROJECT_DIRS.keys()),
                        help="Chon du'an: my_rust_os, remote_desktop, p2p_website ...")
    args = parser.parse_args()

    project_key = detect_project(args)
    output_dir = PROJECT_DIRS[project_key]
    os.makedirs(output_dir, exist_ok=True)

    count = 0
    if args.target_conv:
        found = False
        for b_dir in BRAIN_DIRS:
            path = os.path.join(b_dir, args.target_conv)
            if os.path.isdir(path):
                if process_conversation(b_dir, args.target_conv):
                    count += 1
                    found = True
                    break
        if not found:
            print(f"Conversation {args.target_conv} not found.")
    else:
        for b_dir in BRAIN_DIRS:
            if not os.path.exists(b_dir):
                continue
            for item in os.listdir(b_dir):
                path = os.path.join(b_dir, item)
                if os.path.isdir(path):
                    if process_conversation(b_dir, item):
                        count += 1

    update_readme()
    print(f"Du'an: {PROJECT_LABELS.get(project_key, project_key)}")
    print(f"Luu vao: {output_dir}")
    print(f"Done processing {count} conversations.")
