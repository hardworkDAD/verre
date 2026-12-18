const KEY = "verre:desktop-ssh-hosts";

export interface SshHost {
  destination: string;
  verrePort: number;
}

export function sshHostKey(host: SshHost) {
  return `${host.destination}:${host.verrePort}`;
}

export function normalizeSshHost(destination: string, verrePort: number): SshHost | null {
  const host = destination.trim();
  if (
    host.length > 253 ||
    !/^(?:[A-Za-z0-9][A-Za-z0-9._-]*@)?[A-Za-z0-9][A-Za-z0-9._-]*$/.test(host) ||
    !Number.isInteger(verrePort) || verrePort < 1 || verrePort > 65535
  ) return null;
  return { destination: host, verrePort };
}

export function sanitizeSshHosts(value: unknown): SshHost[] {
  if (!Array.isArray(value)) return [];
  const hosts = new Map<string, SshHost>();
  for (const entry of value) {
    if (typeof entry?.destination !== "string" || typeof entry?.verrePort !== "number") continue;
    const host = normalizeSshHost(entry.destination, entry.verrePort);
    if (host && !hosts.has(sshHostKey(host))) hosts.set(sshHostKey(host), host);
    if (hosts.size === 8) break;
  }
  return [...hosts.values()];
}

export function loadSshHosts(): SshHost[] {
  try {
    return sanitizeSshHosts(JSON.parse(localStorage.getItem(KEY) ?? "null"));
  } catch {
    return [];
  }
}

export function saveSshHosts(value: SshHost[]): SshHost[] {
  const hosts = sanitizeSshHosts(value);
  try {
    localStorage.setItem(KEY, JSON.stringify(hosts));
  } catch {
    // The current window can still select its recent hosts.
  }
  return hosts;
}
