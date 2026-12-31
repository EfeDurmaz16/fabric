import { expect, test } from "bun:test";
import { SpillHistory } from "../src/spill.ts";

const queue = { runner: "vercel", local: "local", localSlots: 2, pending: 1 };

test("sample cold runners only when work remains", () => {
  const history = new SpillHistory();
  expect(history.estimate("vercel")).toBeUndefined();
  expect(history.allow({ ...queue, pending: 0 })).toBe(false);
  expect(history.allow(queue)).toBe(true);
  history.observe("vercel", 500);
  expect(history.allow(queue)).toBe(true);
  history.observe("local", 10);
  expect(history.allow(queue)).toBe(false);
  expect(history.allow({ ...queue, runner: "daytona" })).toBe(true);
});

test("spill when another local wave would finish later, keep ties local", () => {
  const history = new SpillHistory();
  history.observe("local", 20);
  history.observe("vercel", 60);
  expect(history.allow({ ...queue, pending: 7 })).toBe(true);
  expect(history.allow({ ...queue, pending: 6 })).toBe(false);
  expect(history.allow({ ...queue, pending: 4, localSlots: 1 })).toBe(true);
  history.observe("vercel", 20);
  history.observe("vercel", 10);
  expect(history.estimate("vercel")).toBe(25);
  expect(history.estimate("local")).toBe(20);
  expect(history.allow({ ...queue, pending: 3 })).toBe(true);
  expect(history.allow({ ...queue, pending: 2 })).toBe(false);
});

test("reject invalid observations and queue inputs without changing history", () => {
  const history = new SpillHistory();
  history.observe("local", 12);
  for (const bad of [-1, NaN, Infinity, 0]) {
    expect(() => history.observe("local", bad)).toThrow();
  }
  for (const bad of [-1, NaN, Infinity, 1.5, Number.MAX_SAFE_INTEGER + 1]) {
    expect(() => history.allow({ ...queue, pending: bad })).toThrow();
    expect(() => history.allow({ ...queue, localSlots: bad })).toThrow();
  }
  expect(() => history.allow({ ...queue, localSlots: 0 })).toThrow();
  expect(() => history.allow({ ...queue, local: queue.runner })).toThrow();
  expect(() => history.observe("", 1)).toThrow();
  expect(() => history.estimate("bad runner")).toThrow();
  expect(() => history.allow({ ...queue, runner: "" })).toThrow();
  expect(history.estimate("local")).toBe(12);
});
