// Session handling. The Loco backend issues a JWT from POST /api/auth/login; we
// keep it in localStorage and send it as `Authorization: Bearer` on every
// request. Any 401 clears it and sends the user back to /login.

const TOKEN_KEY = "loco-admin.token";
const NAME_KEY = "loco-admin.name";

export function getToken(): string | null {
  try {
    return localStorage.getItem(TOKEN_KEY);
  } catch {
    return null;
  }
}

export function getUserName(): string | null {
  try {
    return localStorage.getItem(NAME_KEY);
  } catch {
    return null;
  }
}

export function setSession(token: string, name: string): void {
  localStorage.setItem(TOKEN_KEY, token);
  localStorage.setItem(NAME_KEY, name);
}

export function clearSession(): void {
  try {
    localStorage.removeItem(TOKEN_KEY);
    localStorage.removeItem(NAME_KEY);
  } catch {
    /* storage unavailable */
  }
}

/** Only same-origin absolute paths are valid post-login targets. */
export function safeNext(next: string | null | undefined): string {
  if (!next?.startsWith("/") || next.startsWith("//") || next.startsWith("/login")) {
    return "/";
  }
  return next;
}

export function loginUrl(next?: string): string {
  const n = safeNext(next);
  return n === "/" ? "/login" : `/login?next=${encodeURIComponent(n)}`;
}
