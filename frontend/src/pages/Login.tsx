import { useState } from "react";
import { redirect, useNavigate, useSearchParams } from "react-router";
import { api } from "../api";
import { getToken, safeNext, setSession } from "../auth";
import { Alert } from "../ui";

export function loginLoader() {
  // Already signed in: skip the form.
  if (getToken()) return redirect("/");
  return null;
}

export function Login() {
  const navigate = useNavigate();
  const [params] = useSearchParams();
  const [email, setEmail] = useState("");
  const [password, setPassword] = useState("");
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);

  async function submit(e: React.FormEvent) {
    e.preventDefault();
    setBusy(true);
    setError(null);
    try {
      const res = await api.login(email.trim(), password);
      setSession(res.token, res.name);
      navigate(safeNext(params.get("next")), { replace: true });
    } catch (err) {
      setError(err instanceof Error ? err.message : "Login failed.");
      setBusy(false);
    }
  }

  return (
    <div className="login-wrap">
      <form className="card login-card" onSubmit={submit}>
        <div className="brand" style={{ marginBottom: 16 }}>
          <div className="logo">L</div>
          <div>
            <div style={{ fontWeight: 600 }}>loco-admin</div>
            <small>operations console</small>
          </div>
        </div>
        <div className="stack" style={{ gap: 12 }}>
          {error ? <Alert tone="err">{error}</Alert> : null}
          <div className="field">
            <label htmlFor="email">Email</label>
            <input id="email" type="text" autoComplete="username" value={email} onChange={(e) => setEmail(e.target.value)} required />
          </div>
          <div className="field">
            <label htmlFor="password">Password</label>
            <input id="password" type="password" autoComplete="current-password" value={password} onChange={(e) => setPassword(e.target.value)} required />
          </div>
          <button className="btn primary" type="submit" disabled={busy} style={{ justifyContent: "center" }}>
            {busy ? "Signing in…" : "Sign in"}
          </button>
        </div>
      </form>
    </div>
  );
}
