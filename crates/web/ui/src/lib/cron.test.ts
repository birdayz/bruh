import { expect, it } from "vitest";
import { describeCron } from "./cron";

it("says the common shapes in words", () => {
  const cases: [string, string][] = [
    ["* * * * *", "Every minute"],
    ["*/15 * * * *", "Every 15 minutes"],
    ["0 * * * *", "Every hour"],
    ["30 * * * *", "Every hour at :30"],
    ["5 */6 * * *", "Every 6 hours at :05"],
    ["0 9 * * *", "Every day at 09:00"],
    ["0 17,9 * * *", "Every day at 09:00 and 17:00"],
    ["30 8 * * 1-5", "Weekdays at 08:30"],
    ["0 10 * * 0,6", "Weekends at 10:00"],
    ["0 9 * * 1", "Every Monday at 09:00"],
    ["0 9 * * 5,1,3", "Every Monday, Wednesday and Friday at 09:00"],
    ["0 9 * * 7", "Every Sunday at 09:00"],
    ["0 9,9 * * *", "Every day at 09:00"],
    ["0 */4 * * *", "Every 4 hours at :00"],
    ["0 6 1 * *", "Monthly on the 1st at 06:00"],
    ["0 6 22 * *", "Monthly on the 22nd at 06:00"],
    ["0 0 24 12 *", "Every year on December 24 at 00:00"],
  ];
  for (const [cron, words] of cases) expect(describeCron(cron), cron).toBe(words);
});

it("does not guess at what it cannot say exactly", () => {
  for (const cron of ["0 9-17 * * *", "0 9 * * MON", "0 9 1 * 1", "*/5 9 * * *", "0 9 * 1 *", "0 25 * * *", "1 2 3", "0 9 L * *",
    // Steps that do not divide their period reset unevenly: :00, :40, then :00 again.
    "*/40 * * * *", "*/45 * * * *", "0 */5 * * *", "0 */16 * * *",
    // Days some months lack.
    "0 9 31 * *", "0 9 29 2 *"])
    expect(describeCron(cron), cron).toBeUndefined();
});
