import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { LogEntry } from "@/shared/api/types";
import { createLogBuffer } from "./logBuffer";

function entry(i: number): LogEntry {
	return { id: String(i), level: "info", target: "server", timestamp: "", message: "" };
}

describe("log history", () => {
	const frames = new Map<number, FrameRequestCallback>();
	beforeEach(() => {
		vi.stubGlobal("requestAnimationFrame", (fn: FrameRequestCallback) => {
			const id = frames.size;
			frames.set(id, fn);
			return id;
		});
		vi.stubGlobal("cancelAnimationFrame", (id: number) => frames.delete(id));
	});
	afterEach(() => {
		frames.clear();
		vi.unstubAllGlobals();
	});

	it("keeps the latest 1000 in arrival order during a long pause", () => {
		const publish = vi.fn();
		const stream = createLogBuffer(1000, publish);
		stream.append(entry(0));
		stream.pause();
		for (let i = 1; i <= 100_000; i++) stream.append(entry(i));
		expect(frames.size).toBe(0);
		expect(publish).not.toHaveBeenCalled();
		stream.resume();
		expect(publish).toHaveBeenCalledExactlyOnceWith(
			Array.from({ length: 1000 }, (_, i) => entry(99_001 + i))
		);
	});

	it("coalesces live bursts, freezes past snapshots and clears queued events", () => {
		const snapshots: LogEntry[][] = [];
		const stream = createLogBuffer(3, (logs) => snapshots.push(logs));
		for (let i = 0; i < 5; i++) stream.append(entry(i));
		expect(frames.size).toBe(1);
		frames.get(0)!(0);
		stream.pause();
		stream.append(entry(5));
		stream.resume();
		stream.pause();
		stream.append(entry(6));
		stream.clear();
		stream.append(entry(7));
		stream.resume();
		expect(snapshots).toEqual([
			[entry(2), entry(3), entry(4)],
			[entry(3), entry(4), entry(5)],
			[],
			[entry(7)],
		]);
	});
});
