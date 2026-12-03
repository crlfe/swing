import { useEffect, useMemo, useRef, useState } from "preact/hooks";
import {
  ContainerInfo,
  DirEntry,
  createContainer,
  destroyContainer,
  listContainers,
  StoreStatus,
  bootstrapStore,
  listDir,
  mkdir,
  promote,
  readFile,
  removePath,
  runCommand,
  storeStatus,
  tierLabel,
  writeFile,
} from "./api";

function joinPath(dir: string, name: string): string {
  return dir ? `${dir}/${name}` : name;
}

function parentPath(path: string): string {
  const i = path.lastIndexOf("/");
  return i <= 0 ? "" : path.slice(0, i);
}

function bytes(n: number): string {
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KiB`;
  return `${(n / (1024 * 1024)).toFixed(1)} MiB`;
}

function tierBadge(tier: ContainerInfo["tier"]) {
  const cls = tier === "vm_container" ? "badge badge-strong" : "badge";
  return <span class={cls}>{tierLabel(tier)}</span>;
}

export function App() {
  const [containers, setContainers] = useState<ContainerInfo[]>([]);
  const [selected, setSelected] = useState<string | null>(null);
  const [newName, setNewName] = useState("demo");
  const [error, setError] = useState<string | null>(null);

  const selectedInfo = useMemo(
    () => containers.find((c) => c.id === selected) ?? null,
    [containers, selected],
  );

  async function refresh() {
    try {
      const list = await listContainers();
      setContainers(list);
      setError(null);
      if (selected && !list.some((c) => c.id === selected)) setSelected(null);
      if (!selected && list.length > 0) setSelected(list[0].id);
    } catch (e) {
      setError(String(e));
    }
  }

  useEffect(() => {
    refresh();
    const timer = setInterval(refresh, 4000);
    return () => clearInterval(timer);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [selected]);

  async function onCreate(e: Event) {
    e.preventDefault();
    try {
      const info = await createContainer(newName);
      setSelected(info.id);
      await refresh();
    } catch (e) {
      setError(String(e));
    }
  }

  async function onDestroy(id: string) {
    try {
      await destroyContainer(id);
      if (selected === id) setSelected(null);
      await refresh();
    } catch (e) {
      setError(String(e));
    }
  }

  return (
    <div class="layout">
      <header class="topbar">
        <div>
          <h1>Swing</h1>
          <p class="muted">Hermetic development environments</p>
        </div>
        <div class="muted">prototype 1 · M0</div>
      </header>

      {error && <div class="error">{error}</div>}

      <StorePanel />

      <div class="columns">
        <aside class="panel">
          <h2>Containers</h2>
          <form class="row" onSubmit={onCreate}>
            <input
              value={newName}
              onInput={(e) => setNewName((e.target as HTMLInputElement).value)}
              placeholder="name"
            />
            <button type="submit">Create</button>
          </form>
          <ul class="list">
            {containers.map((c) => (
              <li
                key={c.id}
                class={c.id === selected ? "selected" : ""}
                onClick={() => setSelected(c.id)}
              >
                <div class="row spread">
                  <strong>{c.name}</strong>
                  {tierBadge(c.tier)}
                </div>
                <div class="muted small">
                  {c.status} · {c.id.slice(0, 8)}
                </div>
              </li>
            ))}
            {containers.length === 0 && (
              <li class="muted">No containers yet. Create one to begin.</li>
            )}
          </ul>
          {selectedInfo && (
            <div class="stack">
              <div class="muted small">workspace: {selectedInfo.workspace}</div>
              <button class="danger" onClick={() => onDestroy(selectedInfo.id)}>
                Destroy
              </button>
            </div>
          )}
        </aside>

        <main class="panel grow">
          {selectedInfo ? (
            <ContainerView key={selectedInfo.id} info={selectedInfo} />
          ) : (
            <p class="muted">Select or create a container.</p>
          )}
        </main>

        <aside class="panel events">
          <h2>Events</h2>
          <EventLog />
        </aside>
      </div>
    </div>
  );
}

function StorePanel() {
  const [status, setStatus] = useState<StoreStatus | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  async function refresh() {
    try {
      setStatus(await storeStatus());
      setError(null);
    } catch (e) {
      setError(String(e));
    }
  }

  useEffect(() => {
    refresh();
  }, []);

  async function run() {
    setBusy(true);
    setError(null);
    try {
      setStatus(await bootstrapStore());
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  }

  return (
    <section class="panel store-panel">
      <div class="row spread">
        <div>
          <h2>Nix store</h2>
          {status ? (
            <span class="muted small">
              {status.bootstrapped
                ? `${status.store_paths} paths · ready`
                : "not bootstrapped"}
            </span>
          ) : (
            <span class="muted small">loading…</span>
          )}
          {error && <div class="note danger-text">{error}</div>}
        </div>
        <button onClick={run} disabled={busy || status?.bootstrapped}>
          {busy
            ? "Bootstrapping…"
            : status?.bootstrapped
              ? "Store ready"
              : "Bootstrap store"}
        </button>
      </div>
    </section>
  );
}

function ContainerView({ info }: { info: ContainerInfo }) {
  return (
    <div class="stack">
      <div class="row spread">
        <h2>{info.name}</h2>
        <div class="row">
          {tierBadge(info.tier)}
          <span class="badge">{info.network}</span>
        </div>
      </div>
      <Terminal id={info.id} />
      <Promote id={info.id} />
      <FileBrowser id={info.id} />
    </div>
  );
}

function Promote({ id }: { id: string }) {
  const [paths, setPaths] = useState("");
  const [note, setNote] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);

  async function run() {
    const list = paths
      .split(/[\s,]+/)
      .map((p) => p.trim())
      .filter(Boolean);
    if (list.length === 0) return;
    setBusy(true);
    setNote(null);
    try {
      const promoted = await promote(id, list);
      setNote(`promoted ${promoted.join(", ")}`);
      setPaths("");
    } catch (e) {
      setNote(String(e));
    } finally {
      setBusy(false);
    }
  }

  return (
    <section class="card">
      <h3>Promote store paths</h3>
      <div class="row">
        <input
          class="mono grow"
          placeholder="/nix/store/…-package"
          value={paths}
          onInput={(e) => setPaths((e.target as HTMLInputElement).value)}
        />
        <button onClick={run} disabled={busy}>
          {busy ? "Promoting…" : "Promote"}
        </button>
      </div>
      {note && <div class="note">{note}</div>}
    </section>
  );
}

function Terminal({ id }: { id: string }) {
  const [command, setCommand] = useState("uname -a && id && ls -la");
  const [output, setOutput] = useState("");
  const [running, setRunning] = useState(false);
  const outRef = useRef<HTMLPreElement>(null);

  async function run(e: Event) {
    e.preventDefault();
    if (running) return;
    setRunning(true);
    setOutput("");
    try {
      await runCommand(id, command, (chunk) =>
        setOutput((prev) => prev + chunk),
      );
    } catch (err) {
      setOutput((prev) => `${prev}\n[error] ${err}\n`);
    } finally {
      setRunning(false);
      outRef.current?.scrollTo(0, outRef.current.scrollHeight);
    }
  }

  return (
    <section class="card">
      <h3>Run a command</h3>
      <form class="row" onSubmit={run}>
        <input
          class="mono grow"
          value={command}
          onInput={(e) => setCommand((e.target as HTMLInputElement).value)}
        />
        <button type="submit" disabled={running}>
          {running ? "Running…" : "Run"}
        </button>
      </form>
      <pre class="terminal" ref={outRef}>
        {output || "Command output appears here."}
      </pre>
    </section>
  );
}

function FileBrowser({ id }: { id: string }) {
  const [path, setPath] = useState("");
  const [entries, setEntries] = useState<DirEntry[]>([]);
  const [openFile, setOpenFile] = useState<string | null>(null);
  const [content, setContent] = useState("");
  const [note, setNote] = useState<string | null>(null);

  async function load(target = path) {
    try {
      setEntries(await listDir(id, target));
      setPath(target);
      setNote(null);
    } catch (e) {
      setNote(String(e));
    }
  }

  useEffect(() => {
    load("").catch(() => undefined);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [id]);

  async function open(entry: DirEntry) {
    const target = joinPath(path, entry.name);
    if (entry.kind === "dir") {
      await load(target);
    } else if (entry.kind === "file") {
      try {
        setContent(await readFile(id, target));
        setOpenFile(target);
        setNote(null);
      } catch (e) {
        setNote(String(e));
      }
    }
  }

  async function save() {
    if (!openFile) return;
    try {
      await writeFile(id, openFile, content);
      setNote(`saved ${openFile}`);
    } catch (e) {
      setNote(String(e));
    }
  }

  async function newFile() {
    const name = prompt("New file name");
    if (!name) return;
    const target = joinPath(path, name);
    try {
      await writeFile(id, target, "");
      await load();
      setOpenFile(target);
      setContent("");
    } catch (e) {
      setNote(String(e));
    }
  }

  async function newDir() {
    const name = prompt("New directory name");
    if (!name) return;
    try {
      await mkdir(id, joinPath(path, name));
      await load();
    } catch (e) {
      setNote(String(e));
    }
  }

  async function remove(entry: DirEntry) {
    if (!confirm(`Delete ${entry.name}?`)) return;
    try {
      await removePath(id, joinPath(path, entry.name));
      if (openFile === joinPath(path, entry.name)) setOpenFile(null);
      await load();
    } catch (e) {
      setNote(String(e));
    }
  }

  return (
    <section class="card">
      <div class="row spread">
        <h3>Files</h3>
        <div class="row">
          <button onClick={newFile}>New file</button>
          <button onClick={newDir}>New folder</button>
        </div>
      </div>
      <div class="row mono small">
        <button
          disabled={!path}
          onClick={() => load(parentPath(path))}
        >
          ..
        </button>
        <span>/{path}</span>
        <button onClick={() => load()}>Refresh</button>
      </div>
      {note && <div class="note">{note}</div>}
      <ul class="list files">
        {entries.map((e) => (
          <li key={e.name} class="row spread">
            <span class="clickable" onClick={() => open(e)}>
              {e.kind === "dir" ? "📁" : "📄"} {e.name}
              {e.kind === "file" && (
                <span class="muted small"> · {bytes(e.size)}</span>
              )}
            </span>
            <button class="link" onClick={() => remove(e)}>
              delete
            </button>
          </li>
        ))}
        {entries.length === 0 && <li class="muted">Empty directory</li>}
      </ul>
      {openFile && (
        <div class="stack">
          <div class="row spread">
            <span class="mono small">{openFile}</span>
            <button onClick={save}>Save</button>
          </div>
          <textarea
            class="mono editor"
            value={content}
            onInput={(e) => setContent((e.target as HTMLTextAreaElement).value)}
          />
        </div>
      )}
    </section>
  );
}

interface LoggedEvent {
  type: string;
  [key: string]: unknown;
}

function EventLog() {
  const [events, setEvents] = useState<LoggedEvent[]>([]);

  useEffect(() => {
    const source = new EventSource("/api/events");
    source.onmessage = (message) => {
      try {
        const event = JSON.parse(message.data) as LoggedEvent;
        setEvents((prev) => [event, ...prev].slice(0, 50));
      } catch {
        /* ignore */
      }
    };
    return () => source.close();
  }, []);

  return (
    <ul class="list small">
      {events.map((event, i) => (
        <li key={i}>
          <span class="mono">{event.type}</span>
          <pre class="event-json">{JSON.stringify(event, null, 2)}</pre>
        </li>
      ))}
      {events.length === 0 && <li class="muted">No events yet.</li>}
    </ul>
  );
}
