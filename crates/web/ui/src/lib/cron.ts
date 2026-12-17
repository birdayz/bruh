/**
 * Five cron fields (minute, hour, day of month, month, day of week) said in
 * words, for the common shapes; `undefined` for any other, which a caller
 * shows as the expression itself. Never a guess: a shape this does not know
 * exactly is not described.
 */
const DAYS = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
const MONTHS = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];

const number = (field: string, min: number, max: number) => {
  if (!/^\d{1,2}$/.test(field)) return undefined;
  const n = Number(field);
  return n >= min && n <= max ? n : undefined;
};
/** A comma list of plain numbers, each in range. */
const list = (field: string, min: number, max: number) => {
  const parts = field.split(",").map((part) => number(part, min, max));
  return parts.every((n) => n !== undefined) ? (parts as number[]) : undefined;
};
/** A step that repeats evenly: one dividing the field's period (60 minutes, 24 hours). */
const step = (field: string, period: number) => {
  const match = /^\*\/(\d{1,2})$/.exec(field);
  const n = match ? Number(match[1]) : NaN;
  return n >= 1 && n < period && period % n === 0 ? n : undefined;
};
const and = (words: string[]) => (words.length < 2 ? words.join("") : `${words.slice(0, -1).join(", ")} and ${words.at(-1)}`);
const ordinal = (n: number) => `${n}${n % 10 === 1 && n !== 11 ? "st" : n % 10 === 2 && n !== 12 ? "nd" : n % 10 === 3 && n !== 13 ? "rd" : "th"}`;
const clock = (hour: number, minute: number) => `${String(hour).padStart(2, "0")}:${String(minute).padStart(2, "0")}`;

/** Days of the week, Monday first; 7 is Sunday too. */
function weekdays(field: string): string | undefined {
  if (field === "1-5") return "weekdays";
  if (field === "0,6" || field === "6,0" || field === "6,7" || field === "6-7") return "weekends";
  const days = list(field, 0, 7);
  if (!days) return undefined;
  const sorted = [...new Set(days.map((d) => d % 7))].sort((a, b) => ((a + 6) % 7) - ((b + 6) % 7));
  return and(sorted.map((d) => DAYS[d]));
}

export function describeCron(expression: string): string | undefined {
  const fields = expression.trim().split(/\s+/);
  if (fields.length !== 5) return undefined;
  const [minute, hour, dom, month, dow] = fields;
  const everyDay = dom === "*" && month === "*" && dow === "*";
  if (everyDay && hour === "*") {
    if (minute === "*") return "Every minute";
    const n = step(minute, 60);
    if (n) return n === 1 ? "Every minute" : `Every ${n} minutes`;
    const m = number(minute, 0, 59);
    if (m !== undefined) return m === 0 ? "Every hour" : `Every hour at :${String(m).padStart(2, "0")}`;
    return undefined;
  }
  const m = number(minute, 0, 59);
  if (m === undefined) return undefined;
  const everyHours = step(hour, 24);
  if (everyDay && everyHours) return `Every ${everyHours} hours at :${String(m).padStart(2, "0")}`;
  const hours = list(hour, 0, 23);
  if (!hours) return undefined;
  const at = `at ${and([...new Set(hours)].sort((a, b) => a - b).map((h) => clock(h, m)))}`;
  if (everyDay) return `Every day ${at}`;
  if (dom === "*" && month === "*") {
    const days = weekdays(dow);
    if (!days) return undefined;
    return days === "weekdays" ? `Weekdays ${at}` : days === "weekends" ? `Weekends ${at}` : `Every ${days} ${at}`;
  }
  // Days some months lack (29th to 31st) do not run every month or year.
  const day = number(dom, 1, 28);
  if (day === undefined || dow !== "*") return undefined;
  if (month === "*") return `Monthly on the ${ordinal(day)} ${at}`;
  const mo = number(month, 1, 12);
  return mo === undefined ? undefined : `Every year on ${MONTHS[mo - 1]} ${day} ${at}`;
}
