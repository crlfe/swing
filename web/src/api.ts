export type NodeKind = "physical" | "virtual";
export type Network = "none" | "unrestricted";
export type ContainerStatus = "creating" | "running" | "exited" | "failed";

export interface ContainerInfo {
  id: string;
  name: string;
  node_kind: NodeKind;
  status: ContainerStatus;
  network: Network;
  workspace: string;
  pid: number | null;
  created_at_ms: number;
}

export type FileKind = "file" | "dir" | "symlink" | "other";

export interface DirEntry {
  name: string;
  kind: FileKind;
  size: number;
}

export function nodeKindLabel(kind: NodeKind): string {
  return kind === "virtual" ? "virtual" : "physical";
}

async function check(res: Response): Promise<Response> {
  if (res.ok) return res;
  let message = `${res.status} ${res.statusText}`;
  try {
    const body = await res.json();
    if (body && body.error) message = body.error;
  } catch {
    /* ignore */
  }
  throw new Error(message);
}

async function json<T>(res: Response): Promise<T> {
  return (await (await check(res)).json()) as T;
}

export interface NodeInfo {
  id: string;
  kind: NodeKind;
  status: string;
  image: string | null;
}

export async function listNodes(): Promise<NodeInfo[]> {
  const res = await fetch("/api/nodes");
  return json<NodeInfo[]>(res);
}

export async function createVirtualNode(image: string): Promise<NodeInfo> {
  const res = await fetch("/api/nodes", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ kind: "virtual", image }),
  });
  return json<NodeInfo>(res);
}

export async function deleteNode(id: string): Promise<void> {
  await check(await fetch(`/api/nodes/${id}`, { method: "DELETE" }));
}

export async function listContainers(node: string): Promise<ContainerInfo[]> {
  const res = await fetch(`/api/nodes/${node}/containers`);
  return json<ContainerInfo[]>(res);
}

export async function createContainer(
  node: string,
  name: string,
): Promise<ContainerInfo> {
  const res = await fetch(`/api/nodes/${node}/containers`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ name }),
  });
  return json<ContainerInfo>(res);
}

export async function currentDiskImage(): Promise<string | null> {
  const body = await json<{ image: string | null }>(
    await fetch("/api/disk-images/current"),
  );
  return body.image;
}

export async function buildDiskImage(): Promise<string> {
  const res = await fetch("/api/disk-images", { method: "POST" });
  const body = await json<{ image: string }>(res);
  return body.image;
}

export async function startAgent(id: string): Promise<void> {
  await check(
    await fetch(`/api/containers/${id}/agent`, { method: "POST" }),
  );
}

export async function destroyContainer(id: string): Promise<void> {
  await check(await fetch(`/api/containers/${id}`, { method: "DELETE" }));
}

export async function listDir(id: string, path: string): Promise<DirEntry[]> {
  const res = await fetch(
    `/api/containers/${id}/fs?path=${encodeURIComponent(path)}`,
  );
  return json<DirEntry[]>(res);
}

export async function readFile(id: string, path: string): Promise<string> {
  const res = await check(
    await fetch(`/api/containers/${id}/fs/content?path=${encodeURIComponent(path)}`),
  );
  return await res.text();
}

export async function writeFile(
  id: string,
  path: string,
  content: string,
): Promise<void> {
  await check(
    await fetch(`/api/containers/${id}/fs/content?path=${encodeURIComponent(path)}`, {
      method: "PUT",
      body: content,
    }),
  );
}

export async function mkdir(id: string, path: string): Promise<void> {
  await check(
    await fetch(`/api/containers/${id}/fs/mkdir`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ path }),
    }),
  );
}

export async function removePath(id: string, path: string): Promise<void> {
  await check(
    await fetch(`/api/containers/${id}/fs?path=${encodeURIComponent(path)}`, {
      method: "DELETE",
    }),
  );
}

export async function runCommand(
  id: string,
  command: string,
  onData: (chunk: string) => void,
): Promise<void> {
  const res = await check(
    await fetch(`/api/containers/${id}/exec`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ argv: ["sh", "-c", command] }),
    }),
  );
  if (!res.body) throw new Error("response has no body");
  const reader = res.body.getReader();
  const decoder = new TextDecoder();
  for (;;) {
    const { done, value } = await reader.read();
    if (done) break;
    onData(decoder.decode(value, { stream: true }));
  }
}

export interface StoreStatus {
  bootstrapped: boolean;
  store_paths: number;
  nix_version: string | null;
}

export async function storeStatus(): Promise<StoreStatus> {
  const res = await fetch("/api/store");
  return json<StoreStatus>(res);
}

export async function bootstrapStore(): Promise<StoreStatus> {
  const res = await fetch("/api/bootstrap", { method: "POST" });
  return json<StoreStatus>(res);
}

export async function promote(
  id: string,
  paths: string[],
): Promise<string[]> {
  const res = await fetch(`/api/containers/${id}/promote`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ paths }),
  });
  const body = await json<{ promoted: string[] }>(res);
  return body.promoted;
}
