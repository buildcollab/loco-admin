import { NavLink, Outlet, useNavigate } from "react-router";
import { clearSession, getUserName } from "./auth";

const NAV = [
  { to: "/", label: "Overview", end: true },
  { to: "/jobs", label: "Background Jobs", end: false },
  { to: "/scheduler", label: "Scheduler", end: false },
  { to: "/servers", label: "Servers", end: false },
];

export function Layout() {
  const navigate = useNavigate();
  const name = getUserName();
  function signOut() {
    clearSession();
    navigate("/login", { replace: true });
  }
  return (
    <div className="shell">
      <aside className="sidebar">
        <div className="brand">
          <div className="logo">L</div>
          <div>
            <div style={{ fontWeight: 600 }}>loco-admin</div>
            <small>operations console</small>
          </div>
        </div>
        <nav className="nav">
          {NAV.map((n) => (
            <NavLink key={n.to} to={n.to} end={n.end}>
              {n.label}
            </NavLink>
          ))}
        </nav>
        <div className="sidebar-foot">
          {name ? <div className="faint" style={{ fontSize: 12, marginBottom: 6 }}>Signed in as {name}</div> : null}
          <button type="button" className="btn ghost sm" onClick={signOut}>Sign out</button>
        </div>
      </aside>
      <main className="main">
        <Outlet />
      </main>
    </div>
  );
}
