#!/usr/bin/env python3
"""Check every C binding in src/gui.rs (and optionally src/output/native.rs)
against GObject introspection data:
- argument count (instance and GError** included)
- return void-ness (returning void vs non-void)
- enum/flags constants (e.g. SEARCH_FLAGS vs GtkTextSearchFlags)
- non-const pointer direction for known mutating TextIter APIs
usage: gui_abi_audit.py src/gui.rs [src/output/native.rs ...]   (exit 1 on any mismatch)"""
import re, sys, warnings
warnings.filterwarnings("ignore")
import gi
try:
    gi.require_version("GIRepository", "2.0")
except ValueError:
    gi.require_version("GIRepository", "3.0")
from gi.repository import GIRepository as GIR
repo = GIR.Repository.get_default() if hasattr(GIR.Repository, "get_default") else GIR.Repository()
NAMESPACES = [("Gtk","4.0"),("Adw","1"),("Gio","2.0"),("GLib","2.0"),("GObject","2.0"),("Gdk","4.0"),("Gsk","4.0"),("Pango","1.0"),("PangoCairo","1.0"),("GdkPixbuf","2.0")]
loaded = []
for ns, v in NAMESPACES:
    try:
        repo.require(ns, v, 0)
        loaded.append(ns)
    except Exception:
        pass

table = {}
def add_fn(fi):
    try:
        sym = fi.get_symbol()
    except Exception:
        return
    is_method = fi.is_method() if hasattr(fi, "is_method") else bool(fi.get_flags() & GIR.FunctionInfoFlags.IS_METHOD)
    throws = fi.can_throw_gerror()
    n = fi.get_n_args() + (1 if is_method else 0) + (1 if throws else 0)
    ret_tag = fi.get_return_type().get_tag()
    is_void = (ret_tag == GIR.TypeTag.VOID) and not fi.get_return_type().is_pointer()
    table[sym] = (n, is_void)

def walk(info):
    if isinstance(info, GIR.FunctionInfo):
        add_fn(info); return
    if hasattr(info, "get_n_methods"):
        for i in range(info.get_n_methods()):
            add_fn(info.get_method(i))
    if hasattr(info, "get_n_constructors"):
        for i in range(info.get_n_constructors()):
            add_fn(info.get_constructor(i))

for ns in loaded:
    for i in range(repo.get_n_infos(ns)):
        walk(repo.get_info(ns, i))

def split_args(s):
    depth = 0; parts = []; cur = ""
    for ch in s:
        if ch in "(<": depth += 1
        elif ch in ")>": depth -= 1
        if ch == "," and depth == 0:
            if cur.strip(): parts.append(cur.strip())
            cur = ""
        else:
            cur += ch
    if cur.strip(): parts.append(cur.strip())
    return parts

def extract_sig(src, start):
    i = start; depth = 1
    while depth:
        c = src[i]
        if c == "(": depth += 1
        elif c == ")": depth -= 1
        i += 1
    args = src[start:i-1]
    tail = src[i:i+60].lstrip()
    ret = ""
    if tail.startswith("->"):
        m = re.match(r"->\s*([^,;\n}\)]+)", tail)
        if m:
            ret = m.group(1).strip()
    return args, ret

bad = 0; checked = 0; unknown = []
REVIEWED = {
    "gtk_text_buffer_create_tag (varargs)",
    "gtk_text_buffer_insert_with_tags_by_name (varargs)",
    "g_object_set (varargs)",
    "gtk_snapshot_free_to_node",
    "g_timeout_add",
    "g_signal_connect_data",
    "g_timeout_add_seconds",
    "gdk_pixbuf_get_pixels",
    "g_bytes_new_with_free_func",
    "g_type_check_instance_is_a",
    "gtk_dialog_get_type",
}

for path in sys.argv[1:]:
    src = open(path).read()
    bindings = []
    # Match gs! / gopt! macros in gui.rs
    for m in re.finditer(r'g(?:s|opt)!\((?:\w+[ ,]*)?"(\w+)", unsafe extern "C" fn\(', src):
        bindings.append((m.group(1), m.end()))
    # Match define_api! entries in output/native.rs
    for m in re.finditer(r':\s*unsafe extern "C" fn\(', src):
        line_end = src.find(";", m.end())
        if line_end != -1:
            sym_m = re.search(r'=\s*\w+,\s*"(\w+)"', src[m.end():line_end])
            if sym_m:
                bindings.append((sym_m.group(1), m.end()))
    # Match helper structs using tf()
    for st in re.finditer(r'struct (\w+)\s*\{(.*?)\n\}', src, re.S):
        fields = {m.group(1): st.start(2) + m.end() for m in re.finditer(
            r'(\w+): unsafe extern "C" fn\(', st.group(2))}
        if not fields:
            continue
        impl = re.search(r'impl ' + re.escape(st.group(1)) + r'\s*\{(.*?)\n\}', src, re.S)
        if impl:
            for m in re.finditer(r'(\w+): tf\(\w+, "(\w+)"\)\?', impl.group(1)):
                if m.group(1) in fields:
                    bindings.append((m.group(2), fields[m.group(1)]))
    # Match ad-hoc `let ...: ... unsafe extern "C" fn(...) = tf(..., "sym")`
    for m in re.finditer(r'unsafe extern "C" fn\([^;{}]*?tf\(\w+,\s*"(\w+)"\)', src):
        fn_pos = m.group(0).find("fn(") + m.start() + 3
        bindings.append((m.group(1), fn_pos))

    is_native = path.endswith("native.rs")
    for name, start in bindings:
        args, ret = extract_sig(src, start)
        variadic = "..." in args
        arg_list = split_args(args.replace("...", ""))
        n = len(arg_list)
        if name == "g_signal_connect_data":
            # Verify 6th parameter (GConnectFlags) is 32-bit c_uint, not c_ulong.
            if len(arg_list) != 6 or arg_list[5] != "c_uint":
                bad += 1
                print(f"MISMATCH {name}: connect_flags must be c_uint, got {arg_list}")
            checked += 1
            continue
        if name == "gtk_text_buffer_create_child_anchor":
            if len(arg_list) >= 2 and "*const" in arg_list[1]:
                bad += 1
                print(f"MISMATCH {name}: GtkTextIter* is mutated in place and must be *mut")
        if name not in table:
            if is_native and (name.startswith("cairo_") or name.startswith("rsvg_")):
                continue  # Cairo / librsvg C functions are outside GIR namespaces
            unknown.append(name + (" (varargs)" if variadic else ""))
            continue
        checked += 1
        c_n, c_is_void = table[name]
        if c_n != n:
            bad += 1
            print(f"MISMATCH {name}: rust {n} args, C {c_n}")
        rust_is_void = (ret == "" or ret == "()")
        if rust_is_void != c_is_void:
            bad += 1
            print(f"MISMATCH {name}: return void mismatch (rust ret={ret!r}, C void={c_is_void})")

    # Verify SEARCH_FLAGS constant in gui.rs against GtkTextSearchFlags
    m = re.search(r"const SEARCH_FLAGS:\s*c_uint\s*=\s*([^;]+);", src)
    if m:
        gi.require_version("Gtk", "4.0")
        from gi.repository import Gtk
        expected = int(Gtk.TextSearchFlags.TEXT_ONLY | Gtk.TextSearchFlags.CASE_INSENSITIVE)
        expr = m.group(1).strip()
        if not re.fullmatch(r"[0-9|\s]+", expr):
            bad += 1
            print(f"MISMATCH SEARCH_FLAGS: unexpected expression {expr!r}")
        else:
            actual = eval(expr, {"__builtins__": {}}, {})
            checked += 1
            if actual != expected:
                bad += 1
                print(f"MISMATCH SEARCH_FLAGS: rust {actual} ({expr}), expected {expected}")

print(f"checked {checked} bindings, mismatches {bad}")
new = [u for u in unknown if u not in REVIEWED]
if new:
    print("NOT INTROSPECTABLE, review by hand and add to REVIEWED:", ", ".join(new))
sys.exit(1 if bad or new else 0)
