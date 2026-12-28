"""QuestStub - run placeholder processes named like Discord-detectable games.

Pick a game (or paste its Application ID), press Start, and a tiny stub.exe
is copied to games/<id>/<exe name> and launched. See README.md.
"""
from __future__ import annotations

import os
import queue
import sys
import threading
import time
import tkinter as tk
from pathlib import Path
from tkinter import filedialog, messagebox, ttk

import core

APP_DIR = Path(__file__).resolve().parent
GAMES_DIR = APP_DIR / "games"
CACHE_FILE = APP_DIR / "gamelist-cache.json"
STUB_FILE = APP_DIR / "stub.exe"
QUEST_SECONDS = 15 * 60  # most game quests ask for 15 minutes


def mmss(sec: int) -> str:
    return f"{sec // 60:02d}:{sec % 60:02d}"


def fmt_elapsed(sec: int) -> str:
    return mmss(sec) + ("  \u2714" if sec >= QUEST_SECONDS else "")


def fmt_age(sec: float) -> str:
    s = max(0, int(sec))
    if s < 60:
        return "just now"
    if s < 3600:
        return f"{s // 60}m old"
    if s < 86400:
        return f"{s // 3600}h old"
    return f"{s // 86400}d old"


def fmt_cache_status(count: int, age: float, updating: bool = False) -> str:
    suffix = ", updating..." if updating else ""
    return f"{count:,} games (cache, {fmt_age(age)}{suffix})"


class App(ttk.Frame):
    def __init__(self, root: tk.Tk):
        super().__init__(root, padding=8)
        self.root = root
        self.pack(fill="both", expand=True)
        self.runner = core.Runner(GAMES_DIR, STUB_FILE)
        self.rpc = core.DiscordRPC()
        self.games: list[dict] = []
        self.shown: dict[str, dict] = {}
        self.selected: dict | None = None
        self.exe_choices: list[dict] = []
        self.row_to_key: dict[str, str] = {}
        self.row_counter = 0
        self.q: queue.Queue = queue.Queue()
        self._loading = False
        self._rpc_busy = False
        self._pending_go_id: str | None = None

        self._build()
        self.log(f"Folder: {APP_DIR}")
        if sys.platform != "win32":
            self.log("Not Windows: stub.exe cannot run here (UI preview only).")
        if not STUB_FILE.is_file():
            self.log("WARNING: stub.exe is missing next to questtool.py.")
        self.reload_list(force=False)
        self.after(50, self._tick)
        root.protocol("WM_DELETE_WINDOW", self.on_close)

    # ---------------------------------------------------------------- layout
    def _build(self):
        top = ttk.Frame(self)
        top.pack(fill="x")
        ttk.Label(top, text="Search:").pack(side="left")
        self.search_var = tk.StringVar()
        e = ttk.Entry(top, textvariable=self.search_var, width=28)
        e.pack(side="left", padx=(4, 12))
        e.focus_set()
        self.search_var.trace_add("write", lambda *_: self.refresh_list())

        ttk.Label(top, text="Application ID:").pack(side="left")
        self.id_var = tk.StringVar()
        ide = ttk.Entry(top, textvariable=self.id_var, width=22)
        ide.pack(side="left", padx=4)
        ide.bind("<Return>", lambda _e: self.go_id())
        ttk.Button(top, text="Go", width=4, command=self.go_id).pack(side="left")

        ttk.Button(top, text="Load file...", command=self.load_file).pack(side="right")
        self.reload_btn = ttk.Button(top, text="Reload list", command=lambda: self.reload_list(force=True))
        self.reload_btn.pack(side="right", padx=4)
        status_row = ttk.Frame(self)
        status_row.pack(fill="x", pady=(2, 4))
        self.status_var = tk.StringVar(value="Loading game list...")
        ttk.Label(status_row, textvariable=self.status_var, foreground="#666").pack(side="left")
        self.progress = ttk.Progressbar(status_row, mode="indeterminate", length=140)

        mid = ttk.PanedWindow(self, orient="horizontal")
        mid.pack(fill="both", expand=True)

        left = ttk.Frame(mid)
        self.tree = ttk.Treeview(left, columns=("name", "id"), show="headings", selectmode="browse", height=10)
        self.tree.heading("name", text="Game")
        self.tree.heading("id", text="Application ID")
        self.tree.column("name", width=270)
        self.tree.column("id", width=185)
        sb = ttk.Scrollbar(left, orient="vertical", command=self.tree.yview)
        self.tree.configure(yscrollcommand=sb.set)
        self.tree.pack(side="left", fill="both", expand=True)
        sb.pack(side="right", fill="y")
        self.tree.bind("<<TreeviewSelect>>", self.on_select)
        mid.add(left, weight=3)

        right = ttk.Frame(mid, padding=(12, 0, 0, 0))
        self.name_var = tk.StringVar(value="Select a game")
        ttk.Label(right, textvariable=self.name_var, font=("TkDefaultFont", 12, "bold"),
                  wraplength=280, justify="left").pack(anchor="w")
        self.gid_var = tk.StringVar()
        ttk.Label(right, textvariable=self.gid_var, foreground="#666").pack(anchor="w", pady=(0, 10))
        ttk.Label(right, text="Executable (Windows):").pack(anchor="w")
        self.exe_var = tk.StringVar()
        self.exe_box = ttk.Combobox(right, textvariable=self.exe_var, state="readonly", width=38)
        self.exe_box.pack(anchor="w", pady=(2, 4))
        self.exe_note_var = tk.StringVar()
        ttk.Label(right, textvariable=self.exe_note_var, foreground="#9a6700",
                  wraplength=280, justify="left").pack(anchor="w", pady=(0, 8))
        act_row = ttk.Frame(right)
        act_row.pack(anchor="w")
        self.start_btn = ttk.Button(act_row, text="Start", command=self.start_selected, state="disabled")
        self.start_btn.pack(side="left")
        self.rpc_btn = ttk.Button(act_row, text="Start RPC", command=self.toggle_rpc, state="disabled")
        self.rpc_btn.pack(side="left", padx=(6, 0))
        self.rpc_status_var = tk.StringVar()
        ttk.Label(right, textvariable=self.rpc_status_var, foreground="#1a7f37",
                  wraplength=280, justify="left").pack(anchor="w", pady=(6, 0))
        ttk.Label(right, foreground="#666", wraplength=280, justify="left",
                  text="Accept the quest in Discord first, then Start and leave it running "
                       "until the quest shows complete.").pack(anchor="w", pady=(10, 0))
        mid.add(right, weight=2)

        ttk.Label(self, text="Running").pack(anchor="w", pady=(8, 2))
        self.run_tree = ttk.Treeview(self, columns=("game", "exe", "pid", "time"), show="headings",
                                     selectmode="browse", height=4)
        for c, t, w in (("game", "Game", 220), ("exe", "Executable", 260), ("pid", "PID", 70), ("time", "Elapsed", 100)):
            self.run_tree.heading(c, text=t)
            self.run_tree.column(c, width=w)
        self.run_tree.pack(fill="x")
        self.run_tree.tag_configure("done", foreground="#1a7f37")

        btns = ttk.Frame(self)
        btns.pack(fill="x", pady=6)
        ttk.Button(btns, text="Stop selected", command=self.stop_selected).pack(side="left")
        ttk.Button(btns, text="Stop all", command=self.stop_all).pack(side="left", padx=4)
        ttk.Button(btns, text="Clean up unused stubs", command=self.cleanup).pack(side="left", padx=(16, 4))
        ttk.Button(btns, text="Open games folder", command=self.open_games).pack(side="left")

        self.log_box = tk.Text(self, height=6, state="disabled", wrap="word", relief="flat",
                               background="#f4f4f4")
        self.log_box.pack(fill="x")

    # ------------------------------------------------------------------ util
    def log(self, msg: str):
        self.log_box.configure(state="normal")
        self.log_box.insert("end", f"{time.strftime('%H:%M:%S')}  {msg}\n")
        self.log_box.see("end")
        self.log_box.configure(state="disabled")

    # ------------------------------------------------------------- game list
    def _set_busy(self, busy: bool, show_bar: bool = False):
        self._loading = busy
        self.reload_btn.configure(state="disabled" if busy else "normal")
        if show_bar:
            if not self.progress.winfo_ismapped():
                self.progress.pack(side="right")
            self.progress.start(12)
        else:
            self.progress.stop()
            if self.progress.winfo_ismapped():
                self.progress.pack_forget()

    def reload_list(self, force: bool = True):
        if self._loading:
            return
        self._set_busy(True, show_bar=False)
        have_games = bool(self.games)
        if not have_games:
            self.status_var.set("Loading game list...")

        def work():
            cached = core.load_cached_games(CACHE_FILE)
            if cached is not None:
                games, age = cached
                needs_refresh = force or age >= core.CACHE_TTL
                self.q.put(("cache", (games, age, needs_refresh)))
                if not needs_refresh:
                    return
            elif not have_games:
                self.q.put(("downloading", None))
            else:
                self.q.put(("status", f"{len(self.games):,} games (updating...)"))

            try:
                games, source = core.refresh_game_list(CACHE_FILE, cached=cached)
                self.q.put(("updated", (games, source)))
            except Exception as e:
                if cached is not None or have_games:
                    age = cached[1] if cached is not None else None
                    self.q.put(("refresh_error", (age, str(e))))
                else:
                    self.q.put(("error", str(e)))

        threading.Thread(target=work, daemon=True).start()

    def load_file(self):
        p = filedialog.askopenfilename(title="Game list (JSON)", filetypes=[("JSON", "*.json"), ("All files", "*.*")])
        if not p:
            return
        try:
            self.set_games(core.load_game_file(p), f"file {Path(p).name}")
        except Exception as e:
            messagebox.showerror("QuestStub", f"Could not read that file:\n{e}")

    def set_games(self, games: list[dict], source: str):
        self.games = games
        self.status_var.set(f"{len(games):,} games ({source})")
        self.log(f"Game list ready: {len(games):,} games ({source}).")
        self.refresh_list()

    def refresh_list(self, pin: dict | None = None):
        t0 = time.perf_counter()
        results = core.search(self.games, self.search_var.get())
        if pin is not None and pin not in results:
            results = [pin] + results
        self.shown = {g["id"]: g for g in results}
        self.tree.delete(*self.tree.get_children())
        for g in results:
            self.tree.insert("", "end", iid=g["id"], values=(g["name"], g["id"]))
        core._dbg(f"treeview_populate={(time.perf_counter() - t0) * 1000:.1f}ms rows={len(results)}")

    def _select_game(self, g: dict):
        self.search_var.set("")
        self.refresh_list(pin=g)
        self.tree.selection_set(g["id"])
        self.tree.see(g["id"])
        self.on_select()

    def _finish_pending_go(self):
        gid = self._pending_go_id
        self._pending_go_id = None
        if not gid:
            return
        g = core.find_by_id(self.games, gid)
        if g is not None:
            self._select_game(g)
        else:
            self.log(f"ID {gid} is not in Discord's detectable list (checked latest list).")

    def go_id(self):
        gid = self.id_var.get().strip()
        if not core.ID_RE.fullmatch(gid):
            self.log("Application ID must be digits only.")
            return
        g = core.find_by_id(self.games, gid)
        if g is not None:
            self._select_game(g)
            return
        self._pending_go_id = gid
        if self._loading:
            self.log(f"ID {gid} not in cached list; waiting for update...")
        else:
            self.log(f"ID {gid} not in cached list; checking Discord for new games...")
            self.reload_list(force=True)

    def on_select(self, _evt=None):
        sel = self.tree.selection()
        if not sel:
            return
        g = self.shown.get(sel[0])
        if g is None:
            return
        self.selected = g
        self.name_var.set(g["name"])
        self.gid_var.set(f"Application ID: {g['id']}")
        self.exe_choices = sorted(g["exes"], key=lambda e: (e["is_launcher"], e["name"]))
        if self.exe_choices:
            self.exe_box.configure(state="readonly")
            self.exe_box["values"] = [
                e["name"] + ("   [launcher]" if e["is_launcher"] else "") for e in self.exe_choices
            ]
            self.exe_box.current(0)
            self.exe_note_var.set("")
        else:
            default_exe = core.default_exe_name(g["name"])
            self.exe_box.configure(state="normal")
            self.exe_box["values"] = [default_exe]
            self.exe_var.set(default_exe)
            self.exe_note_var.set(
                "No Windows .exe listed by Discord for this game. Use Start RPC, or enter a custom .exe."
            )
        self.start_btn.configure(state="normal")
        self._update_rpc_controls()

    def _update_rpc_controls(self):
        if self._rpc_busy:
            self.rpc_btn.configure(text="Connecting...", state="disabled")
        elif self.rpc.active:
            self.rpc_btn.configure(text="Stop RPC", state="normal")
            self.rpc_status_var.set(f"RPC active: {self.rpc.game_name} ({fmt_elapsed(self.rpc.elapsed)})")
        else:
            state = "normal" if self.selected is not None else "disabled"
            self.rpc_btn.configure(text="Start RPC", state=state)
            self.rpc_status_var.set("")

    # -------------------------------------------------------------- running
    def start_selected(self):
        if not self.selected:
            return
        g = self.selected
        idx = self.exe_box.current()
        if self.exe_choices and 0 <= idx < len(self.exe_choices):
            exe_name = self.exe_choices[idx]["name"]
        else:
            exe_name = self.exe_var.get().strip()
        try:
            s = self.runner.start(g["id"], g["name"], exe_name)
        except core.StubError as e:
            self.log(f"Could not start: {e}")
            return
        self.row_counter += 1
        iid = f"r{self.row_counter}"
        self.row_to_key[iid] = s.key
        self.run_tree.insert("", "end", iid=iid, values=(g["name"], exe_name, getattr(s.proc, "pid", "?"), "00:00"))
        self.log(f"Started {exe_name} for {g['name']} (PID {getattr(s.proc, 'pid', '?')}).")

    def toggle_rpc(self):
        if self._rpc_busy:
            return
        if self.rpc.active:
            name = self.rpc.game_name
            self.rpc.stop()
            self._update_rpc_controls()
            self.log(f"Stopped Discord RPC ({name}).")
            return
        if not self.selected:
            return
        g = self.selected
        self._rpc_busy = True
        self._update_rpc_controls()

        def work():
            try:
                self.rpc.start(g["id"], g["name"])
                self.q.put(("rpc_ok", (g["id"], g["name"])))
            except Exception as e:
                self.q.put(("rpc_err", str(e)))

        threading.Thread(target=work, daemon=True).start()

    def _remove_row(self, key: str):
        for iid, k in list(self.row_to_key.items()):
            if k == key:
                if self.run_tree.exists(iid):
                    self.run_tree.delete(iid)
                del self.row_to_key[iid]

    def stop_selected(self):
        sel = self.run_tree.selection()
        if not sel:
            return
        key = self.row_to_key.get(sel[0])
        if key:
            if self.runner.stop(key):
                self.log("Stopped.")
            self._remove_row(key)

    def stop_all(self):
        n = self.runner.stop_all()
        for iid in list(self.row_to_key):
            if self.run_tree.exists(iid):
                self.run_tree.delete(iid)
        self.row_to_key.clear()
        self.log(f"Stopped {n} process(es).")

    def cleanup(self):
        removed, errors = self.runner.cleanup()
        self.log(f"Removed {len(removed)} unused game folder(s)." if removed else "Nothing to clean up.")
        for e in errors:
            self.log(f"Could not remove {e}")

    def open_games(self):
        GAMES_DIR.mkdir(exist_ok=True)
        if sys.platform == "win32":
            os.startfile(GAMES_DIR)  # noqa: S606 - local folder we created
        else:
            self.log(f"Games folder: {GAMES_DIR}")

    # ----------------------------------------------------------------- loop
    def _tick(self):
        try:
            while True:
                kind, payload = self.q.get_nowait()
                if kind == "cache":
                    games, age, updating = payload
                    self.status_var.set(fmt_cache_status(len(games), age, updating=updating))
                    if not self.games:
                        self.games = games
                        self.log(f"Loaded {len(games):,} games from cache ({fmt_age(age)}).")
                        self.refresh_list()
                    if not updating:
                        self._set_busy(False)
                elif kind == "downloading":
                    self.status_var.set("Downloading game list...")
                    self._set_busy(True, show_bar=True)
                elif kind == "status":
                    self.status_var.set(payload)
                elif kind == "updated":
                    games, source = payload
                    self._set_busy(False)
                    if source == "not_modified" and self.games:
                        self.status_var.set(f"{len(self.games):,} games (updated just now)")
                        self.log("Game list is up to date (304 Not Modified).")
                    else:
                        self.set_games(games, "updated just now")
                    self._finish_pending_go()
                elif kind == "refresh_error":
                    age, err = payload
                    self._set_busy(False)
                    if age is not None:
                        self.status_var.set(fmt_cache_status(len(self.games), age, updating=False))
                    else:
                        self.status_var.set(f"{len(self.games):,} games")
                    self.log(f"Background update failed (using cached list): {err}")
                    self._finish_pending_go()
                elif kind == "rpc_ok":
                    gid, name = payload
                    self._rpc_busy = False
                    self._update_rpc_controls()
                    self.log(f"Discord RPC active for {name} (ID {gid}).")
                elif kind == "rpc_err":
                    self._rpc_busy = False
                    self._update_rpc_controls()
                    self.log(f"Discord RPC failed: {payload}")
                else:
                    self._set_busy(False)
                    self._pending_go_id = None
                    self.status_var.set("Game list unavailable")
                    self.log(payload)
        except queue.Empty:
            pass
        for s in self.runner.reap():
            self._remove_row(s.key)
            self.log(f"{s.exe_name} exited after {mmss(s.elapsed)}.")
        for iid, key in self.row_to_key.items():
            s = self.runner.running.get(key)
            if s and self.run_tree.exists(iid):
                self.run_tree.set(iid, "time", fmt_elapsed(s.elapsed))
                self.run_tree.item(iid, tags=("done",) if s.elapsed >= QUEST_SECONDS else ())
        if self.rpc.active:
            self.rpc_status_var.set(f"RPC active: {self.rpc.game_name} ({fmt_elapsed(self.rpc.elapsed)})")
        self.after(200, self._tick)

    def on_close(self):
        if self.runner.running or self.rpc.active:
            if not messagebox.askyesno("QuestStub", "Stop all running stubs and quit?"):
                return
            self.runner.stop_all()
            self.rpc.stop()
        self.root.destroy()


def main():
    root = tk.Tk()
    root.title("QuestStub")
    root.geometry("860x640")
    root.minsize(760, 560)
    App(root)
    root.mainloop()


if __name__ == "__main__":
    main()
