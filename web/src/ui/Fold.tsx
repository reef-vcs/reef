// A titled section that folds into `<details>` where `folded` (the inbox's on a
// phone, R3.40; the landing page's Recent, R3.34).
import type { ReactNode } from "react";

export function Fold({
  title,
  count,
  folded,
  open = false,
  children,
}: {
  title: string;
  count: number | undefined;
  folded: boolean;
  /** It holds the item the page was opened at. */
  open?: boolean;
  children: ReactNode;
}) {
  const heading = (
    <h2>
      {title} {count !== undefined && <span className="secondary">({count})</span>}
    </h2>
  );
  return (
    <section className="inbox-bucket" aria-label={title}>
      {folded ? (
        <details open={open}>
          <summary>{heading}</summary>
          {children}
        </details>
      ) : (
        <>
          {heading}
          {children}
        </>
      )}
    </section>
  );
}
