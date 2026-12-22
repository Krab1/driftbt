<script lang="ts">
  import { t, td } from "../i18n.svelte";
  import type { ScheduleSlot } from "../api";
  import { MAX_KIB } from "../rate";
  import { addSlot, DAYS, describeSlot, fromTime, hasDay, toggleDay, toTime } from "../schedule";
  import { ui } from "../stores/ui.svelte";
  import Icon from "./Icon.svelte";

  const schedule = $derived(ui.settings!.schedule);

  // Changes are applied to the stored schedule, not the one on screen, which lags while earlier saves run.
  type Schedule = typeof schedule;
  const save = (change: (cur: Schedule) => Partial<Schedule>) => ui.saveSettings((s) => ({ schedule: { ...s.schedule, ...change(s.schedule) } }));
  const edit = (i: number, change: (slot: ScheduleSlot) => Partial<ScheduleSlot>) => save((c) => ({ slots: c.slots.map((s, j) => (j === i ? { ...s, ...change(s) } : s)) }));
  const patch = (i: number, p: Partial<ScheduleSlot>) => edit(i, () => p);
  /** Sets the day to the opposite of what the button showed, so a second click before the redraw doesn't undo the first. */
  const flipDay = (i: number, day: number, shown: boolean) => edit(i, (s) => ({ days: hasDay(s.days, day) === shown ? toggleDay(s.days, day) : s.days }));
  // Until a removal is saved the rows on screen are out of date, so they are off: a click or an edit then
  // could hit the wrong slot.
  let removing = $state(false);
  const remove = async (i: number) => {
    if (removing) return;
    removing = true;
    const count = schedule.slots.length;
    // Another window may have removed one meanwhile: then this index means a different slot.
    await save((c) => (c.slots.length === count ? { slots: c.slots.filter((_, j) => j !== i) } : {}));
    removing = false;
  };
  const kib = (e: Event) => {
    const n = Math.floor(Number((e.currentTarget as HTMLInputElement).value));
    return Number.isFinite(n) && n > 0 ? Math.min(n, MAX_KIB) : 0;
  };
  const time = (e: Event, fallback: number) => fromTime((e.currentTarget as HTMLInputElement).value) ?? fallback;
</script>

<div class="field">
  <span>{t("Scheduled speed limits")}</span>
  <label class="check"><input type="checkbox" checked={schedule.enabled} onchange={(e) => { const enabled = e.currentTarget.checked; save(() => ({ enabled })); }} /> {t("Use different limits at certain times")}</label>
  <small>{t("While a slot is active its limits replace the ones above, even when \"Limit transfer speed\" is off. Zero means no limit in that direction.")}</small>

  {#each schedule.slots as s, i (i)}
    <div class="slot" role="group" aria-label={t("Slot {n}: {what}", { n: i + 1, what: describeSlot(s) })}>
      <div class="days" role="group" aria-label={t("Days")}>
        {#each DAYS as d, day (d)}
          <button class="day" disabled={removing} class:on={hasDay(s.days, day)} aria-pressed={hasDay(s.days, day)} aria-label={td(d)} onclick={() => flipDay(i, day, hasDay(s.days, day))}>{td(d)[0]}</button>
        {/each}
      </div>
      <label>{t("From")} <input type="time" disabled={removing} value={toTime(s.from_min)} onchange={(e) => patch(i, { from_min: time(e, s.from_min) })} /></label>
      <label>{t("to")} <input type="time" disabled={removing} value={toTime(s.to_min)} onchange={(e) => patch(i, { to_min: time(e, s.to_min) })} /></label>
      <label>{t("Down")} <input type="number" disabled={removing} min="0" step="50" inputmode="numeric" value={s.down_kib || ""} placeholder={t("None")} onchange={(e) => patch(i, { down_kib: kib(e) })} /> {t("KiB/s")}</label>
      <label>{t("Up")} <input type="number" disabled={removing} min="0" step="50" inputmode="numeric" value={s.up_kib || ""} placeholder={t("None")} onchange={(e) => patch(i, { up_kib: kib(e) })} /> {t("KiB/s")}</label>
      <button class="btn ghost icon" aria-label={t("Remove slot {n}", { n: i + 1 })} disabled={removing} onclick={() => remove(i)}><Icon name="x" size={14} /></button>
      <small class="sum">{describeSlot(s)}{s.from_min > s.to_min ? t(" — runs past midnight into the next day") : ""}</small>
    </div>
  {/each}

  <button class="btn add" onclick={() => { const seen = schedule.slots.length; save((c) => addSlot(c, seen)); }}><Icon name="plus" />{t("Add a time slot")}</button>
</div>

<style>
  .field {
    display: grid;
    gap: 8px;
  }
  .field > span {
    color: var(--text-secondary);
    font-size: 12px;
  }
  small {
    color: var(--text-muted);
  }
  .check {
    display: flex;
    gap: 8px;
    align-items: center;
  }
  input[type="checkbox"] {
    accent-color: var(--accent);
    margin: 0;
  }
  .slot {
    display: flex;
    flex-wrap: wrap;
    gap: 8px 12px;
    align-items: center;
    padding: 10px;
    border: 1px solid var(--border);
    border-radius: var(--radius);
  }
  .slot label {
    display: flex;
    gap: 6px;
    align-items: center;
  }
  .days {
    display: flex;
    gap: 2px;
  }
  .day {
    width: 26px;
    height: 26px;
    border: 1px solid var(--border-strong);
    border-radius: var(--radius);
    background: transparent;
    font-size: 11px;
  }
  .day.on {
    background: var(--selected);
    color: var(--accent-fg);
    border-color: var(--accent);
    font-weight: 500;
  }
  input[type="time"],
  input[type="number"] {
    height: 28px;
    padding: 0 6px;
    border: 1px solid var(--border-strong);
    border-radius: var(--radius);
    background: var(--bg);
    user-select: text;
  }
  input[type="number"] {
    width: 78px;
    text-align: right;
  }
  .sum {
    flex-basis: 100%;
  }
  .add {
    width: fit-content;
  }
</style>
