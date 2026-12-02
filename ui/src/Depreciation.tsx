// An asset's depreciation: its book value over time (what was booked solid, what is planned dashed,
// a period that could not be booked in red with the reason), and every period in a table. Pointing
// at the line, or the arrow keys on it, reads one period: its amount, what the asset was worth after
// it, and the journal entry that booked it.

import { useQuery } from "@tanstack/react-query";
import { type KeyboardEvent, type PointerEvent, useEffect, useMemo, useRef, useState } from "react";
import { StatePanel } from "@ferrum/kit";
import { daysBetween } from "./dates";
import { list } from "./data";
import { compact, dayText } from "./format";
import { plot } from "./money";
import type { Asset } from "./types";
import { type Point, type PointKind, type ValueEvent, valueSeries } from "./value";
import { t as tr, isolate } from "@ferrum/client";

const H = 232;
/** The tooltip's width in pixels, so it can be kept inside the drawing. */
const TIP = 208;
const M = { top: 14, right: 16, bottom: 30, left: 58 };

const TIME = (iso: string) => Date.parse(`${iso}T00:00:00Z`);
const monthYear = (t: number) => new Date(t).toLocaleDateString(undefined, { month: "short", year: "numeric", timeZone: "UTC" });

const WORDS: Record<PointKind, string> = {
  get start() { return tr("Put in use"); },
  get booked() { return tr("Booked"); },
  get due() { return tr("Due"); },
  get planned() { return tr("Planned"); },
  get failed() { return tr("Could not be booked"); },
  get adjustment() { return tr("Revalued"); },
  get repair() { return tr("Repair added"); },
  get disposal() { return tr("Left the books"); },
};

/** What changed value besides depreciation, so the line can show its steps. */
function useValueEvents(asset: Asset) {
  return useQuery({
    queryKey: ["assets", "value-events", asset.id, asset.version],
    queryFn: async ({ signal }): Promise<ValueEvent[]> => {
      const [adjustments, repairs] = await Promise.all([
        list<{ adjustment_date: string; difference_amount: string }>("AssetValueAdjustment", { filters: [["asset", "=", asset.id], ["docstatus", "=", 1]], fields: "adjustment_date,difference_amount", limit: 200 }, signal)
          .then((r) => r.rows)
          // Not everyone may read these: the line is then only as exact as the rest allows (see `exact`).
          .catch(() => []),
        list<{ completion_date: string; repair_cost: string }>("AssetRepair", { filters: [["asset", "=", asset.id], ["docstatus", "=", 1], ["capitalize_repair_cost", "=", true]], fields: "completion_date,repair_cost", limit: 200 }, signal)
          .then((r) => r.rows)
          .catch(() => []),
      ]);
      return [
        ...adjustments.map((a): ValueEvent => ({ date: a.adjustment_date, amount: a.difference_amount, kind: "adjustment", label: tr("Revalued") })),
        ...repairs.filter((r) => r.completion_date).map((r): ValueEvent => ({ date: r.completion_date, amount: r.repair_cost, kind: "repair", label: tr("Repair added to its value") })),
      ];
    },
  });
}

/** What a point changed, in words. */
function changeText(p: Point, money: (v: unknown) => string): string {
  const amount = money(p.change.replace("-", ""));
  if (p.kind === "disposal") return tr("Taken off the books");
  if (p.kind === "adjustment") return plot(p.change) < 0 ? tr("Written down by {amount}", { amount }) : tr("Written up by {amount}", { amount });
  if (p.kind === "repair") return tr("Added {amount}", { amount });
  return tr("Depreciation {amount}", { amount });
}

const titleOf = (p: Point) => (p.kind === "adjustment" || p.kind === "repair" ? p.label : WORDS[p.kind]);

function Chart({ points, today, money }: { points: Point[]; today: string; money: (v: unknown) => string }) {
  const [active, setActive] = useState<number | null>(null);
  // The drawing is as wide as its box, so a unit is a pixel and its words keep their size on a phone.
  const box = useRef<HTMLDivElement>(null);
  const [W, setWidth] = useState(640);
  useEffect(() => {
    const el = box.current;
    if (!el || typeof ResizeObserver === "undefined") return;
    const watch = new ResizeObserver(([entry]) => setWidth(Math.max(260, Math.round(entry.contentRect.width))));
    watch.observe(el);
    return () => watch.disconnect();
  }, []);
  const geometry = useMemo(() => {
    const times = points.map((p) => TIME(p.date));
    const t0 = Math.min(...times);
    const t1 = Math.max(...times, t0 + 86_400_000);
    const top = Math.max(1, ...points.map((p) => plot(p.value)));
    const x = (iso: string) => M.left + ((TIME(iso) - t0) / (t1 - t0)) * (W - M.left - M.right);
    const y = (v: number) => M.top + (1 - v / top) * (H - M.top - M.bottom);
    const at = points.map((p) => ({ x: x(p.date), y: y(plot(p.value)) }));
    const booked = points.map((p, i) => (p.booked ? i : -1)).filter((i) => i >= 0);
    const solid = booked.map((i, n) => `${n ? "L" : "M"}${at[i].x.toFixed(1)} ${at[i].y.toFixed(1)}`).join(" ");
    const lastBooked = booked.length ? booked[booked.length - 1] : 0;
    const planned = points.map((_, i) => i).filter((i) => i >= lastBooked && (i === lastBooked || !points[i].booked));
    const dashed = planned.map((i, n) => `${n ? "L" : "M"}${at[i].x.toFixed(1)} ${at[i].y.toFixed(1)}`).join(" ");
    const now = TIME(today) >= t0 && TIME(today) <= t1 ? x(today) : null;
    return { t0, t1, top, at, solid, dashed, now };
  }, [points, today, W]);

  const nearest = (e: PointerEvent<SVGSVGElement>) => {
    const box = e.currentTarget.getBoundingClientRect();
    const px = ((e.clientX - box.left) / box.width) * W;
    let best = 0;
    geometry.at.forEach((p, i) => {
      if (Math.abs(p.x - px) < Math.abs(geometry.at[best].x - px)) best = i;
    });
    setActive(best);
  };
  const onKeyDown = (e: KeyboardEvent<HTMLDivElement>) => {
    const last = points.length - 1;
    const next = e.key === "ArrowRight" ? Math.min(last, (active ?? -1) + 1) : e.key === "ArrowLeft" ? Math.max(0, (active ?? 1) - 1) : e.key === "Home" ? 0 : e.key === "End" ? last : null;
    if (e.key === "Escape") setActive(null);
    if (next === null) return;
    e.preventDefault();
    setActive(next);
  };
  const p = active === null ? null : points[active];
  const ticks = [0, 0.5, 1];
  const many = points.length > 60;

  return (
    <div ref={box} className="ast-chart" tabIndex={0} role="group" aria-label={tr("Book value over time. Use the left and right arrow keys to read each period.")} onKeyDown={onKeyDown}>
      <svg viewBox={`0 0 ${W} ${H}`} role="presentation" onPointerMove={nearest} onPointerDown={nearest}>
        {ticks.map((f) => {
          const yy = M.top + (1 - f) * (H - M.top - M.bottom);
          return (
            <g key={f}>
              <line className="ast-grid-line" x1={M.left} x2={W - M.right} y1={yy} y2={yy} />
              <text className="ast-axis" x={M.left - 8} y={yy + 4} textAnchor="end">
                {isolate(compact(geometry.top * f))}
              </text>
            </g>
          );
        })}
        <text className="ast-axis" x={M.left} y={H - 8}>
          {isolate(monthYear(geometry.t0))}
        </text>
        <text className="ast-axis" x={W - M.right} y={H - 8} textAnchor="end">
          {isolate(monthYear(geometry.t1))}
        </text>
        {geometry.now !== null && (
          <g>
            <line className="ast-now" x1={geometry.now} x2={geometry.now} y1={M.top} y2={H - M.bottom} />
            <text className="ast-axis" x={geometry.now} y={H - 8} textAnchor="middle">
              {tr("Today")}
            </text>
          </g>
        )}
        <path className="ast-line-planned" d={geometry.dashed} fill="none" />
        <path className="ast-line-booked" d={geometry.solid} fill="none" />
        {points.map((pt, i) =>
          many && !["adjustment", "repair", "failed", "disposal"].includes(pt.kind) && i !== active ? null : (
            <circle key={pt.key} className={`ast-point ast-point-${pt.kind}`} data-active={i === active || undefined} cx={geometry.at[i].x} cy={geometry.at[i].y} r={i === active ? 5 : 3.5} />
          ),
        )}
      </svg>
      {p && active !== null && (
        <div
          className="ast-tip"
          data-below={geometry.at[active].y < H * 0.5 || undefined}
          style={{ left: `${Math.min(Math.max(geometry.at[active].x, TIP / 2 + 4), Math.max(W - TIP / 2 - 4, TIP / 2 + 4))}px`, top: `${geometry.at[active].y}px`, width: TIP }}
        >
          <strong>
            {isolate(titleOf(p))}, {isolate(dayText(p.date))}
          </strong>
          {p.kind !== "start" && <div>{isolate(changeText(p, money))}</div>}
          <div>{tr("Worth")} {tr("{value} after", { value: money(p.value) })}</div>
          {p.entry && (
            <a href={`/open/JournalEntry/${p.entry}`} target="_blank" rel="noreferrer">
              {tr("Journal entry")}
            </a>
          )}
          {p.error && <div className="ast-tip-error">{isolate(p.error)}</div>}
        </div>
      )}
      <p className="sr-only" aria-live="polite">
        {p ? (p.kind === "start" ? tr("{p}, {value}: worth {value3} after.", { p: titleOf(p), value: dayText(p.date), value3: money(p.value) }) : tr("{p}, {value}: {value1}; worth {value3} after.", { p: titleOf(p), value: dayText(p.date), value3: money(p.value), value1: changeText(p, money) })) : ""}
      </p>
    </div>
  );
}

export function Depreciation({ asset, today, money }: { asset: Asset; today: string; money: (v: unknown) => string }) {
  const events = useValueEvents(asset);
  const series = useMemo(() => valueSeries(asset, events.data ?? [], today), [asset, events.data, today]);
  const { points } = series;

  if (asset.calculate_depreciation === false) {
    return (
      <StatePanel kind="empty" title={tr("This asset does not depreciate")}>
        {tr("It stays on the books at")} {isolate(money(asset.value_after_depreciation))}.
      </StatePanel>
    );
  }
  const waiting = points.filter((p) => !p.booked && p.kind !== "start");
  const next = waiting[0];
  const stuck = waiting.filter((p) => p.kind === "failed" || p.kind === "due");
  const last = points.filter((p) => p.booked && p.kind === "booked").at(-1);
  const byUse = points.some((p) => p.units);

  return (
    <div className="stack ast-depr">
      {/* A draft books nothing yet, so nothing of its is overdue. */}
      {stuck.length > 0 && (asset.docstatus ?? 0) === 1 && (
        <div className="alert alert-error" role="alert">
          <div className="alert-body">
            <strong>{stuck.some((p) => p.error) ? tr("Depreciation could not be booked.") : tr("Depreciation is due and not booked yet.")}</strong>{isolate(" ")}
            {stuck[0].error ? stuck[0].error : tr("Due since {value}; the books are updated every minute.", { value: dayText(stuck[0].date) })}
          </div>
        </div>
      )}
      <p className="muted ast-summary">
        {last ? tr("Booked up to {value}. ", { value: dayText(last.date) }) : tr("Nothing booked yet. ")}
        {next ? (daysBetween(today, next.date) < 0 ? tr("Next: {value} was due {value3}.", { value: money(next.change.replace("-", "")), value3: dayText(next.date) }) : tr("Next: {value} on {value3}.", { value: money(next.change.replace("-", "")), value3: dayText(next.date) })) : tr("Nothing more is planned.")}
      </p>
      {points.length < 2 ? (
        <p className="muted">{tr("No depreciation is planned for this asset.")}</p>
      ) : (
        <Chart points={points} today={today} money={money} />
      )}
      {!series.exact && events.isSuccess && <p className="ast-note">{tr("Revaluations and repairs are not all shown to you, so the early part of the line is only as exact as what you can see. The present and the plan are the books'.")}</p>}
      <div className="table-wrap">
        <table className="table ast-schedule">
          <caption className="sr-only">{tr("Every period of the depreciation schedule")}</caption>
          <thead>
            <tr>
              <th scope="col">{tr("Date")}</th>
              <th scope="col">{tr("What")}</th>
              {byUse && (
                <th scope="col" className="num">
                  {tr("Units")}
                </th>
              )}
              <th scope="col" className="num">
                {tr("Change")}
              </th>
              <th scope="col" className="num">
                {tr("Worth after")}
              </th>
            </tr>
          </thead>
          <tbody>
            {points.map((pt) => (
              <tr key={pt.key} data-kind={pt.kind}>
                <td className="nowrap">{isolate(dayText(pt.date))}</td>
                <td>
                  <span className={`badge ${pt.kind === "booked" ? "badge-green" : pt.kind === "failed" ? "badge-red" : pt.kind === "due" ? "badge-amber" : pt.kind === "planned" ? "" : "badge-blue"}`}>{isolate(WORDS[pt.kind])}</span>
                  {pt.entry && (
                    <>
                      {isolate(" ")}
                      <a className="faint" href={`/open/JournalEntry/${pt.entry}`} target="_blank" rel="noreferrer">
                        {tr("entry")}
                      </a>
                    </>
                  )}
                  {pt.error && <div className="ast-reason">{isolate(pt.error)}</div>}
                </td>
                {byUse && <td className="num">{pt.units ? isolate(pt.units) : ""}</td>}
                <td className="num">{pt.kind === "start" ? "" : money(pt.change)}</td>
                <td className="num">{isolate(money(pt.value))}</td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>
    </div>
  );
}
