declare const __SWING_WEB_BUILD__: string;

import { Terminal as XTerm } from "@xterm/xterm";
import { FitAddon } from "@xterm/addon-fit";
import { useEffect, useMemo, useRef, useState } from "preact/hooks";
import {
  ContainerInfo,
  DirEntry,
  NodeInfo,
  NodeKind,
  StoreStatus,
  bootstrapStore,
  buildDiskImage,
  createContainer,
  createVirtualNode,
  currentDiskImage,
  deleteNode,
  destroyContainer,
  listContainers,
  listDir,
  listNodes,
  mkdir,
  promote,
  readFile,
  removePath,
  runCommand,
  startAgent,
  storeStatus,
  nodeKindLabel,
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

function nodeKindBadge(kind: NodeKind) {
  const cls = kind === "virtual" ? "badge badge-strong" : "badge";
  return <span class={cls}>{nodeKindLabel(kind)}</span>;
}

export function App() {
  const [nodes, setNodes] = useState<NodeInfo[]>([]);
  const [node, setNode] = useState("host");
  const [containers, setContainers] = useState<ContainerInfo[]>([]);
  const [selected, setSelected] = useState<string | null>(null);
  const [newName, setNewName] = useState("demo");
  const [refreshError, setRefreshError] = useState<string | null>(null);
  const [actionError, setActionError] = useState<string | null>(null);
  const [tick, setTick] = useState(0);
  const error = actionError ?? refreshError;

  const selectedInfo = useMemo(
    () => containers.find((c) => c.id === selected) ?? null,
    [containers, selected],
  );
  const currentNode = nodes.find((p) => p.id === node) ?? null;

  async function refresh() {
    try {
      const [ns, cs] = await Promise.all([listNodes(), listContainers(node)]);
      setNodes(ns);
      setContainers(cs);
      setRefreshError(null);
      setSelected((prev) =>
        prev && cs.some((c) => c.id === prev) ? prev : (cs[0]?.id ?? null),
      );
    } catch (e) {
      setRefreshError(String(e));
    }
  }

  useEffect(() => {
    refresh();
    const timer = setInterval(refresh, 4000);
    return () => clearInterval(timer);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [node, tick]);

  async function onCreate(e: Event) {
    e.preventDefault();
    setActionError(null);
    try {
      const info = await createContainer(node, newName);
      setSelected(info.id);
      setTick((n) => n + 1);
    } catch (e) {
      setActionError(String(e));
    }
  }

  async function onDestroy(id: string) {
    setActionError(null);
    try {
      await destroyContainer(id);
      if (selected === id) setSelected(null);
      await refresh();
    } catch (e) {
      setActionError(String(e));
    }
  }

  async function onDestroyNode(id: string) {
    if (!confirm(`Destroy node ${id}?`)) return;
    setActionError(null);
    try {
      await deleteNode(id);
      if (node === id) setNode("host");
      setTick((n) => n + 1);
    } catch (e) {
      setActionError(String(e));
    }
  }

  return (
    <div class="layout">
      <header class="topbar">
        <div>
          <h1>Swing</h1>
          <p class="muted">Hermetic development environments</p>
        </div>
        <div class="muted">prototype 1 · M4 · web {__SWING_WEB_BUILD__}</div>
      </header>

      {error && <div class="error">{error}</div>}

      <StorePanel />
      <VirtualNodePanel
        onCreated={(p) => {
          setNode(p.id);
          setTick((n) => n + 1);
        }}
      />

      <div class="columns">
        <aside class="panel">
          <h2>Nodes</h2>
          <ul class="list">
            {nodes.map((p) => (
              <li
                key={p.id}
                class={p.id === node ? "selected" : ""}
                onClick={() => setNode(p.id)}
              >
                <div class="row spread">
                  <strong>{p.id === "host" ? "host" : p.id.slice(0, 8)}</strong>
                  {nodeKindBadge(p.kind)}
                </div>
                {p.id !== "host" && (
                  <button class="link" onClick={() => onDestroyNode(p.id)}>
                    destroy
                  </button>
                )}
              </li>
            ))}
          </ul>

          <h2 style="margin-top:1rem">Containers</h2>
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
                  {nodeKindBadge(c.node_kind)}
                </div>
                <div class="muted small">
                  {c.status} · {c.id.slice(0, 8)}
                </div>
              </li>
            ))}
            {containers.length === 0 && (
              <li class="muted">No containers in this node.</li>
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
            <div class="stack">
              <div class="row spread">
                <h2>{node === "host" ? "Host node" : `Virtual node ${node.slice(0, 8)}`}</h2>
                {currentNode && nodeKindBadge(currentNode.kind)}
              </div>
              <p class="muted">
                {containers.length === 0
                  ? "No containers in this node yet. Create one to get started."
                  : "Select a container from the sidebar."}
              </p>
              {containers.length === 0 && (
                <>
                  <form class="row" onSubmit={onCreate}>
                    <input
                      value={newName}
                      onInput={(e) => setNewName((e.target as HTMLInputElement).value)}
                      placeholder="name"
                    />
                    <button type="submit">Create container</button>
                  </form>
                  {currentNode?.kind === "virtual" && (
                    <p class="muted small">
                      Select the new container, then use the Agent button in its
                      terminal card to launch opencode.
                    </p>
                  )}
                </>
              )}
            </div>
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

function VirtualNodePanel({ onCreated }: { onCreated: (p: NodeInfo) => void }) {
  const [image, setImage] = useState("");
  const [busy, setBusy] = useState<string | null>(null);
  const [note, setNote] = useState<string | null>(null);

  useEffect(() => {
    currentDiskImage()
      .then((cached) => {
        if (cached) setImage(cached);
      })
      .catch(() => undefined);
  }, []);

  async function build() {
    setBusy("build");
    setNote("Building the NixOS disk image; this can take several minutes…");
    try {
      const result = await buildDiskImage();
      setImage(result);
      setNote(`built ${result}`);
    } catch (e) {
      setNote(String(e));
    } finally {
      setBusy(null);
    }
  }

  async function boot() {
    if (!image) return;
    setBusy("boot");
    setNote("Booting virtual node…");
    try {
      const p = await createVirtualNode(image);
      setNote(`started ${p.id}`);
      onCreated(p);
    } catch (e) {
      setNote(String(e));
    } finally {
      setBusy(null);
    }
  }

  return (
    <section class="panel store-panel">
      <div class="row spread">
        <div>
          <h2>Virtual node</h2>
          <span class="muted small">
            qcow2 from the store, no network interface
          </span>
          {note && <div class="note">{note}</div>}
        </div>
        <div class="row">
          <input
            class="mono"
            style="min-width:22rem"
            placeholder="/nix/store/…-nixos-image-….qcow2"
            value={image}
            onInput={(e) => setImage((e.target as HTMLInputElement).value)}
          />
          <button onClick={build} disabled={busy !== null}>
            {busy === "build" ? "Building…" : "Build disk image"}
          </button>
          <button onClick={boot} disabled={busy !== null || !image}>
            {busy === "boot" ? "Booting…" : "Boot virtual node"}
          </button>
        </div>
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
          {nodeKindBadge(info.node_kind)}
          <span class="badge">{info.network}</span>
        </div>
      </div>
      <PtyTerminal id={info.id} agent={info.node_kind === "virtual"} />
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

function PtyTerminal({ id, agent }: { id: string; agent: boolean }) {
  const hostRef = useRef<HTMLDivElement>(null);
  const termRef = useRef<XTerm | null>(null);
  const fitRef = useRef<FitAddon | null>(null);
  const wsRef = useRef<WebSocket | null>(null);
  const [command, setCommand] = useState("bash -l");
  const [status, setStatus] = useState("disconnected");
  const [startingAgent, setStartingAgent] = useState(false);

  useEffect(() => {
    const host = hostRef.current;
    if (!host) return;

    const term = new XTerm({
      cursorBlink: true,
      fontSize: 13,
      fontFamily: "ui-monospace, SFMono-Regular, Menlo, monospace",
      theme: { background: "#0b0d11" },
    });
    const fit = new FitAddon();
    term.loadAddon(fit);
    term.open(host);
    fit.fit();
    termRef.current = term;
    fitRef.current = fit;

    const observer = new ResizeObserver(() => {
      try {
        fit.fit();
      } catch {
        /* the terminal may be closing */
      }
    });
    observer.observe(host);

    const dataSub = term.onData((data) => {
      const ws = wsRef.current;
      if (ws && ws.readyState === WebSocket.OPEN) {
        ws.send(new TextEncoder().encode(data));
      }
    });
    const resizeSub = term.onResize(({ rows, cols }) => {
      const ws = wsRef.current;
      if (ws && ws.readyState === WebSocket.OPEN) {
        ws.send(JSON.stringify({ type: "resize", rows, cols }));
      }
    });

    return () => {
      observer.disconnect();
      dataSub.dispose();
      resizeSub.dispose();
      wsRef.current?.close();
      wsRef.current = null;
      term.dispose();
      termRef.current = null;
      fitRef.current = null;
    };
  }, []);

  function connect(run = command) {
    wsRef.current?.close();
    const term = termRef.current;
    if (!term) return;
    term.reset();
    setStatus("connecting");

    const scheme = location.protocol === "https:" ? "wss" : "ws";
    const ws = new WebSocket(
      `${scheme}://${location.host}/api/containers/${id}/exec/ws`,
    );
    ws.binaryType = "arraybuffer";
    wsRef.current = ws;

    ws.onopen = () => {
      ws.send(
        JSON.stringify({
          type: "start",
          argv: ["sh", "-lc", run || "bash -l"],
          rows: term.rows,
          cols: term.cols,
        }),
      );
      setStatus("connected");
      term.focus();
    };
    ws.onmessage = (event) => {
      if (typeof event.data === "string") {
        try {
          const message = JSON.parse(event.data);
          if (message.type === "exit") {
            setStatus(`exited (${message.code})`);
          } else if (message.type === "error") {
            term.write(`\r\n[error] ${message.message}\r\n`);
            setStatus("error");
          }
        } catch {
          /* ignore unknown text frames */
        }
        return;
      }
      term.write(new Uint8Array(event.data));
    };
    ws.onclose = () => {
      setStatus((prev) => (prev === "connected" ? "disconnected" : prev));
      if (wsRef.current === ws) wsRef.current = null;
    };
    ws.onerror = () => setStatus("error");
  }

  function disconnect() {
    wsRef.current?.close();
    wsRef.current = null;
    setStatus("disconnected");
  }

  async function startAgentSession() {
    const term = termRef.current;
    if (!term) return;
    setStartingAgent(true);
    try {
      await startAgent(id);
      const agentCommand =
        "XDG_CONFIG_HOME=/etc SWING_MODEL_TOKEN=swing-proxy opencode --standalone";
      setCommand(agentCommand);
      connect(agentCommand);
    } catch (e) {
      term.write(`\r\n[error] ${e}\r\n`);
      setStatus("error");
    } finally {
      setStartingAgent(false);
    }
  }

  return (
    <section class="card">
      <div class="row spread">
        <h3>Interactive terminal</h3>
        <span class="muted small">{status}</span>
      </div>
      <div class="row">
        <input
          class="mono grow"
          value={command}
          onInput={(e) => setCommand((e.target as HTMLInputElement).value)}
          placeholder="bash -l"
        />
        <button onClick={() => connect()} disabled={status === "connecting"}>
          {status === "connected" ? "Reconnect" : "Connect"}
        </button>
        <button
          onClick={() => {
            setCommand("opencode --standalone");
            connect("opencode --standalone");
          }}
          disabled={status === "connecting" || !agent}
          title={agent ? undefined : "Agent is only available in virtual-node containers"}
        >
          Agent (opencode)
        </button>
        <button onClick={disconnect} disabled={status !== "connected"}>
          Disconnect
        </button>
      </div>
      <div class="xterm-shell" ref={hostRef} />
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
        <button disabled={!path} onClick={() => load(parentPath(path))}>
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
