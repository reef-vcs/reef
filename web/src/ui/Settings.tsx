// The settings button and its panel (the design pass): the developer-mode
// switch, on a paired phone its pairing (R3.40), the daemon's version, and the links the footer used to hold. A
// plain disclosure: Escape and a click outside close it, as does moving to
// another page.
import { useEffect, useId, useRef, useState } from "react";
import { reefError } from "../api/errors";
import type { Connection } from "../api/connection";
import { device, type Device } from "../device";
import type { GetPushStatusResponse } from "../gen/reef/api/v1/push_pb";
import { installed, pushSupported, refresh, status, turnOff, turnOn } from "../push";
import type { GetDaemonStatusResponse } from "../gen/reef/api/v1/daemon_pb";
import { setDevMode, useDevMode } from "./dev-mode";
import { SettingsIcon } from "./icons";
import { Link, usePath } from "./router";

function Notifications({ connection }: { connection: Connection | null | undefined }) {
  if (!connection) return null;
  return <NotificationsFor connection={connection} />;
}

function NotificationsFor({ connection }: { connection: Connection }) {
  const [answer, setAnswer] = useState<GetPushStatusResponse | null>(null);
  const [on, setOn] = useState(false);
  const [message, setMessage] = useState("");
  const [busy, setBusy] = useState(false);
  useEffect(() => {
    // One run's flag: a new connection's run waits on its own, so the run it
    // replaced cannot write its answer over the new one's.
    const run = { live: true };
    if (pushSupported() && installed()) {
      void (async () => {
        // The row the read reports is the one the refresh stores, so the read
        // comes second: read beside it, the answer is the one before the row.
        await refresh(connection).catch(() => undefined);
        const next = await status(connection).catch(() => null);
        if (run.live && next) {
          setAnswer(next);
          setOn(next.subscribed);
        }
      })();
    }
    return () => {
      run.live = false;
    };
  }, [connection]);
  const available = answer?.available ?? false;
  const reason = !pushSupported()
    ? "This browser has no notifications."
    : !installed()
      ? "Add Reef to the Home Screen to turn on notifications."
      : message || answer?.last?.error || answer?.message || "";
  async function flip() {
    setBusy(true);
    try {
      if (on) {
        await turnOff(connection);
        setOn(false);
        setMessage("Notifications are off.");
        return;
      }
      const turned = await turnOn(connection);
      // The daemon's row is what the tap did; a read that follows may fail,
      // and failing must not turn a switch the person turned on off again.
      setOn(turned.on);
      setMessage(turned.message);
      const next = await status(connection).catch(() => null);
      if (!next) return;
      setAnswer(next);
      setOn(next.subscribed);
    } catch (thrown) {
      setMessage(reefError(thrown).message);
    } finally {
      setBusy(false);
    }
  }
  return (
    <div className="setting">
      <div>
        <div className="setting-name">Notifications</div>
        <div className="secondary">
          {answer === null
            ? "Reading this phone’s subscription."
            : available
              ? "A banner when something needs you, even with Reef closed."
              : "Notifications are off on this daemon."}
        </div>
        {reason && <div className="secondary">{reason}</div>}
      </div>
      <button
        type="button"
        role="switch"
        className="switch"
        aria-label="Notifications"
        aria-checked={on}
        disabled={busy || !available || !pushSupported() || !installed()}
        onClick={() => {
          void flip();
        }}
      />
    </div>
  );
}

function ThisPhone({
  paired,
  connection,
  onUnpair,
}: {
  paired: Device;
  connection?: Connection | null | undefined;
  onUnpair: (() => void) | undefined;
}) {
  const [asking, setAsking] = useState(false);
  const keep = useRef<HTMLButtonElement>(null);
  const ask = useRef<HTMLButtonElement>(null);
  const asked = useRef(false);
  // The button pressed is gone once it is pressed; focus goes to its place.
  useEffect(() => {
    if (asking) keep.current?.focus();
    else if (asked.current) ask.current?.focus();
    asked.current = asking;
  }, [asking]);
  return (
    <section className="settings-phone" aria-label="This phone">
      <h2>This phone</h2>
      <p className="secondary">
        Paired as {paired.name}
        {paired.expiresAt !== null &&
          ` until ${new Date(paired.expiresAt).toLocaleDateString(undefined, { dateStyle: "medium" })}`}
        . It decides with a passkey of its own, which the computer approves.
      </p>
      <Notifications connection={connection} />
      {asking ? (
        <>
          <p>
            This phone forgets its key, in every tab. If anything else may have it, run{" "}
            <code>reef remote token revoke {paired.name}</code> on the computer Reef runs on.
          </p>
          <p className="actions">
            <button type="button" onClick={onUnpair}>
              Unpair
            </button>
            <button
              ref={keep}
              type="button"
              onClick={() => {
                setAsking(false);
              }}
            >
              Keep it
            </button>
          </p>
        </>
      ) : (
        <p className="actions">
          <button
            ref={ask}
            type="button"
            onClick={() => {
              setAsking(true);
            }}
          >
            Unpair this phone
          </button>
        </p>
      )}
    </section>
  );
}

export function Settings({
  status,
  connection,
  onUnpair,
}: {
  status: GetDaemonStatusResponse | null;
  connection?: Connection | null | undefined;
  onUnpair?: (() => void) | undefined;
}) {
  const paired = device();
  // Open on the page it was opened on: moving to another page closes it.
  const path = usePath();
  const [openOn, setOpenOn] = useState<string | null>(null);
  // Forget it once the page changes, so Back does not reopen it.
  if (openOn !== null && openOn !== path) setOpenOn(null);
  const open = openOn === path;
  const setOpen = (next: boolean) => {
    setOpenOn(next ? path : null);
  };
  const dev = useDevMode();
  const panelId = useId();
  const box = useRef<HTMLDivElement>(null);
  const button = useRef<HTMLButtonElement>(null);

  useEffect(() => {
    if (!open) return;
    function onKey(event: KeyboardEvent) {
      if (event.key !== "Escape") return;
      setOpenOn(null);
      button.current?.focus();
    }
    function onPointer(event: PointerEvent) {
      if (box.current && !box.current.contains(event.target as Node)) setOpenOn(null);
    }
    document.addEventListener("keydown", onKey);
    document.addEventListener("pointerdown", onPointer);
    return () => {
      document.removeEventListener("keydown", onKey);
      document.removeEventListener("pointerdown", onPointer);
    };
  }, [open]);

  return (
    <div className="settings" ref={box}>
      <button
        ref={button}
        type="button"
        className="icon-button"
        aria-label="Settings"
        aria-expanded={open}
        aria-controls={panelId}
        onClick={() => {
          setOpen(!open);
        }}
      >
        <SettingsIcon />
      </button>
      {open && (
        <div className="settings-panel" id={panelId} role="group" aria-label="Settings">
          <div className="setting">
            <div>
              <div className="setting-name" id={`${panelId}-dev`}>
                Developer mode
              </div>
              <div className="secondary">Show ids, CLI commands, revsets and exact times.</div>
            </div>
            <button
              type="button"
              role="switch"
              className="switch"
              aria-checked={dev}
              aria-labelledby={`${panelId}-dev`}
              onClick={() => {
                setDevMode(!dev);
              }}
            />
          </div>
          {paired && <ThisPhone paired={paired} connection={connection} onUnpair={onUnpair} />}
          <div className="settings-about">
            <h2>About</h2>
            {status ? (
              <p className="secondary">
                reef-daemon {status.version} · API revision {status.apiRevision}
              </p>
            ) : (
              <p className="secondary">Reading the daemon’s version.</p>
            )}
            <p className="settings-links">
              <Link to="/states">State colors</Link>
              <Link to="/passkeys">Passkeys</Link>
              <a href="/THIRD_PARTY_LICENSES.txt">Third-party licenses</a>
            </p>
          </div>
        </div>
      )}
    </div>
  );
}
