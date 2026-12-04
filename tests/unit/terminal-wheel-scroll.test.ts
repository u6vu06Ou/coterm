import { describe, expect, it } from "vitest";
import {
  consumeTerminalWheelDelta,
  DEFAULT_TERMINAL_WHEEL_MULTIPLIER,
  initialTerminalWheelMapperState,
  type TerminalWheelMapperState,
} from "../../src/renderer/src/components/terminal-wheel-scroll";

function consume(
  state: TerminalWheelMapperState,
  deltaY: number,
  nowMs: number,
  options: { deltaMode?: number; cellHeightPx?: number; rows?: number; multiplier?: number } = {},
) {
  return consumeTerminalWheelDelta({
    deltaY,
    nowMs,
    deltaMode: options.deltaMode ?? 0,
    cellHeightPx: options.cellHeightPx ?? 20,
    rows: options.rows ?? 24,
    ...(options.multiplier === undefined ? {} : { multiplier: options.multiplier }),
  }, state);
}

describe("consumeTerminalWheelDelta", () => {
  it("keeps tiny pixel remainders until they become a whole line", () => {
    let result = consume(initialTerminalWheelMapperState(), -20, 0, { multiplier: 1 });
    expect(result.lines).toBe(-1);
    for (const nowMs of [20, 40, 60, 80]) {
      result = consume(result.state, -4, nowMs, { multiplier: 1 });
      expect(result.lines).toBe(0);
    }
    expect(result.state.residualLines).toBeCloseTo(-0.8);
    result = consume(result.state, -4, 100, { multiplier: 1 });
    expect(result.lines).toBe(-1);
    expect(result.state.residualLines).toBeCloseTo(0);
  });

  it("maps a deltaMode=1 notch (3 DOM lines) to three rows by default", () => {
    const result = consume(initialTerminalWheelMapperState(), 3, 0, { deltaMode: 1 });
    expect(DEFAULT_TERMINAL_WHEEL_MULTIPLIER).toBe(0.6);
    expect(result.lines).toBe(3);
    expect(consume(initialTerminalWheelMapperState(), 1, 0, { deltaMode: 1 }).lines).toBe(1);
    expect(result.state.residualLines).toBeCloseTo(0);
  });

  it("maps Chromium's usual 100px notch to three lines by default", () => {
    expect(consume(initialTerminalWheelMapperState(), -100, 0).lines).toBe(-3);
  });

  it("scales huge deltas proportionally instead of accelerating them", () => {
    const small = consume(initialTerminalWheelMapperState(), 100, 0, { multiplier: 1 });
    const large = consume(initialTerminalWheelMapperState(), 1_000, 0, { multiplier: 1 });
    expect(small.lines).toBe(5);
    expect(large.lines).toBe(50);
    expect(large.lines / small.lines).toBe(10);
  });

  it("drops the opposite-direction residual on direction change", () => {
    const up = consume(initialTerminalWheelMapperState(), -30, 0, { multiplier: 1 });
    expect(up.lines).toBe(-1);
    expect(up.state.residualLines).toBeCloseTo(-0.5);
    const down = consume(up.state, 5, 20, { multiplier: 1 });
    expect(down.lines).toBe(0);
    expect(down.state.residualLines).toBeCloseTo(0.25);
    expect(down.state.direction).toBe(1);
  });

  it("normalizes page deltas using rows and cell height", () => {
    const result = consume(initialTerminalWheelMapperState(), 2, 0, {
      deltaMode: 2,
      cellHeightPx: 18,
      rows: 24,
      multiplier: 1,
    });
    expect(result.lines).toBe(48);
    expect(result.state.residualLines).toBeCloseTo(0);
  });

  it("always gives an isolated small first event at least one line", () => {
    const first = consume(initialTerminalWheelMapperState(), -1, 1_000, { multiplier: 1 });
    expect(first.lines).toBe(-1);
    expect(first.state.residualLines).toBe(0);
    const isolatedAgain = consume(first.state, -1, 1_151, { multiplier: 1 });
    expect(isolatedAgain.lines).toBe(-1);
  });

  it("moves continuously during same-direction slow scrolling", () => {
    let state = initialTerminalWheelMapperState();
    const movements: number[] = [];
    for (let index = 0; index < 6; index += 1) {
      const result = consume(state, -16, index * 100, { multiplier: 1 });
      state = result.state;
      movements.push(result.lines);
    }
    expect(movements.reduce((total, lines) => total + lines, 0)).toBe(-5);
    expect(movements.slice(2)).toEqual([-1, -1, -1, -1]);
  });

  it("ignores zero and non-finite deltas without changing state", () => {
    const state = initialTerminalWheelMapperState();
    expect(consume(state, 0, 0)).toEqual({ lines: 0, state });
    expect(consume(state, Number.NaN, 0)).toEqual({ lines: 0, state });
  });
});
