"""把 Wayland 协议的 XML 转成浏览器端用的表：python3 generate.py wayland.xml xdg-shell.xml linux-dmabuf-v1.xml text-input-unstable-v3.xml > ../static/protocol.ts"""
import json
import sys
import xml.etree.ElementTree as ET

TYPES = {"int": "i", "uint": "u", "fixed": "f", "string": "s", "object": "o", "array": "a", "fd": "h"}


def message(node):
    types, creates = "", None
    for arg in node.iter("arg"):
        if arg.get("type") == "new_id":
            creates = arg.get("interface")
            types += "n" if creates else "sun"  # 没有写明接口的，前面还有名称和版本
        else:
            types += TYPES[arg.get("type")]
    entry = [node.get("name"), types]
    if creates or node.get("type") == "destructor":
        entry.append(creates)
    if node.get("type") == "destructor":
        entry.append(True)
    return entry


print("// 由 protocol/generate.py 生成。每条消息：名称、参数类型、新对象的接口、是否销毁对象。")
print("export const PROTOCOL = {")
for path in sys.argv[1:]:
    for interface in ET.parse(path).getroot().iter("interface"):
        tables = [[message(node) for node in interface.iter(kind)] for kind in ("request", "event")]
        requests, events = (json.dumps(table, separators=(",", ":")) for table in tables)
        print(f"  {interface.get('name')}: {{ requests: {requests}, events: {events} }},")
print("} as const;")
