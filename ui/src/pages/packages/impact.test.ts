import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { PackageDiffProfile, PackageDiffReport } from "@/shared/api/types";
import { readImpactJob } from "@/shared/api/packageImpact";
import { commonProfiles, createImpactMonitor, impactRequest, installedPair, type ImpactState } from "./impact";

const profile: PackageDiffProfile = {
	name: "Synthetic Patient",
	type_name: "Patient",
	status: "changed",
	file: "patient.json",
	url: "https://example.org/StructureDefinition/demo",
	changes: [],
};
const report: PackageDiffReport = { old: "demo@1.0.0", new: "demo@2.0.0", profiles: [profile] };
const installed = ["1.0.0", "2.0.0"].map((version) => ({ name: "demo", version, resourceCount: 1 }));
const request = impactRequest(report, installed, profile.url, 100)!;
const result = {
	id: "job-1",
	status: "completed",
	truncated: true,
	reportsTruncated: false,
	summary: {
		total: 1,
		previouslyValid: 1,
		newlyInvalid: 1,
		newlyValid: 0,
		unchangedValid: 0,
		unchangedInvalid: 0,
		unresolved: 0,
	},
	affected: [
		{
			id: "synthetic",
			status: "newly_invalid",
			issues: [{ code: "required", path: ["Patient", "name", 0, "family"] }],
		},
	],
};
const response = (status: string) =>
	Response.json({ ...result, status }, { status: status === "queued" ? 202 : 200 });

it("allows preview only for distinct installed versions of a single package", () => {
	const reversed = { old: report.new, new: report.old };
	expect(installedPair(reversed, installed)).toBe(true);
	expect(installedPair(reversed, installed.slice(1))).toBe(false);
	expect(installedPair({ ...reversed, new: reversed.old }, installed)).toBe(false);
	expect(installedPair({ ...reversed, new: "other@1.0.0" }, [
		...installed, { ...installed[0], name: "other" },
	])).toBe(false);
});

it("only projects an optional digest from a completed job", () => {
	const graphDigest = "sha256:" + "a".repeat(64);
	expect(readImpactJob({ ...result, graphDigest }).graphDigest).toBe(graphDigest);
	expect(readImpactJob(result).graphDigest).toBeUndefined();
	expect(readImpactJob({ ...result, graphDigest: "secret" }).graphDigest).toBeUndefined();
	expect(readImpactJob({ ...result, graphDigest, status: "running" }).graphDigest).toBeUndefined();
});

it("requires both installed versions and a shared unversioned canonical", () => {
	expect(
		commonProfiles({
			...report,
			profiles: [
				{ ...profile, status: "removed" },
				{ ...profile, status: "added" },
				{ ...profile, replaces: "https://example.org/old" },
				{ ...profile, type_name: "Extension" },
				{ ...profile, url: `${profile.url}|1.0.0` },
				profile,
			],
		}),
	).toEqual([profile]);
	expect(impactRequest(report, installed.slice(1), profile.url, 100)).toBeNull();
	expect(impactRequest(report, installed, null, 100)).toBeNull();
	expect(
		impactRequest(
			{ ...report, new: "demo@latest" },
			[...installed, { name: "demo", version: "latest", resourceCount: 1 }],
			profile.url,
			100,
		),
	).toBeNull();
	for (const limit of [null, 0, -1, 0.5, 501, NaN])
		expect(impactRequest(report, installed, profile.url, limit)).toBeNull();
	for (const limit of [1, 500])
		expect(impactRequest(report, installed, profile.url, limit)?.limit).toBe(limit);
});

it("projects only local IDs, status, counts, issue codes and structural paths", () => {
	const row = result.affected[0];
	const job = readImpactJob({
		...result,
		error: "secret",
		affected: [
			{
				...row,
				resource: { text: "secret" },
				issues: [
					{ ...row.issues[0], message: "secret" },
					{ code: "invalid", path: ["Patient.name.where(value='secret')"] },
				],
			},
		],
	});
	expect(job.affected[0].issues).toEqual([...row.issues, { code: "invalid", path: [] }]);
	expect(JSON.stringify(job)).not.toContain("secret");
	expect(() => readImpactJob(result, "wrong-job")).toThrow();
	expect(() => readImpactJob({ ...result, summary: {} })).toThrow();
});

describe("impact monitor", () => {
	const fetchMock = vi.fn<typeof fetch>();
	let state: ImpactState;
	let monitor: ReturnType<typeof createImpactMonitor>;
	beforeEach(() => {
		vi.useFakeTimers();
		vi.stubGlobal("fetch", fetchMock.mockReset());
		state = {};
		monitor = createImpactMonitor((next) => {
			state = next;
		});
	});
	afterEach(() => {
		monitor.stop();
		vi.unstubAllGlobals();
		vi.useRealTimers();
	});

	it.each(["completed", "failed", "cancelled"])(
		"starts explicitly and stops polling when %s",
		async (status) => {
			await vi.advanceTimersByTimeAsync(5000);
			expect(fetchMock).not.toHaveBeenCalled();
			fetchMock
				.mockResolvedValueOnce(response("queued"))
				.mockResolvedValueOnce(response("running"))
				.mockResolvedValueOnce(response(status));
			const input = { ...request, resource: { text: "secret" } };
			await monitor.start(input);
			expect(fetchMock.mock.calls[0][0]).toBe("/api/packages/impact");
			expect(fetchMock.mock.calls[0][1]).toMatchObject({
				method: "POST",
				credentials: "include",
				cache: "no-store",
			});
			expect(JSON.parse(String(fetchMock.mock.calls[0][1]?.body))).toEqual({
				old: report.old,
				new: report.new,
				profile: profile.url,
				resourceType: "Patient",
				limit: 100,
			});
			await vi.advanceTimersByTimeAsync(10000);
			expect(fetchMock.mock.calls[1]).toMatchObject([
				"/api/packages/impact/job-1",
				{ method: "GET", credentials: "include", cache: "no-store" },
			]);
			expect(state.job?.status).toBe(status);
			expect(fetchMock).toHaveBeenCalledTimes(3);
		},
	);

	it("does not let a stale GET restart polling after DELETE", async () => {
		let resolvePoll!: (response: Response) => void;
		fetchMock
			.mockResolvedValueOnce(response("queued"))
			.mockReturnValueOnce(
				new Promise((resolve) => {
					resolvePoll = resolve;
				}),
			)
			.mockResolvedValueOnce(response("cancelled"));
		await monitor.start(request);
		await vi.advanceTimersByTimeAsync(2000);
		await monitor.cancel(state.job!);
		resolvePoll(response("running"));
		await vi.advanceTimersByTimeAsync(10000);
		expect(fetchMock.mock.calls[2]).toMatchObject([
			"/api/packages/impact/job-1",
			{ method: "DELETE", cache: "no-store" },
		]);
		expect(state.job?.status).toBe("cancelled");
		expect(fetchMock).toHaveBeenCalledTimes(3);
	});

	it("drops stale details on a changed snapshot and permits a new review", async () => {
		fetchMock
			.mockResolvedValueOnce(response("running"))
			.mockResolvedValueOnce(Response.json({ error: "secret" }, { status: 409 }));
		await monitor.start(request);
		await vi.advanceTimersByTimeAsync(10000);
		expect(state.job).toBeUndefined();
		expect(state.error).toContain("Start a new review");
		expect(fetchMock).toHaveBeenCalledTimes(2);
	});

	it("stops on unmount without deleting the job", async () => {
		fetchMock.mockResolvedValueOnce(response("queued"));
		await monitor.start(request);
		monitor.stop();
		await vi.advanceTimersByTimeAsync(10000);
		expect(fetchMock).toHaveBeenCalledTimes(1);
	});

	it("clears the report when permission is denied and never copies server diagnostics", async () => {
		fetchMock
			.mockResolvedValueOnce(response("running"))
			.mockResolvedValueOnce(Response.json({ error: "secret" }, { status: 403 }));
		await monitor.start(request);
		await vi.advanceTimersByTimeAsync(10000);
		expect(state.job).toBeUndefined();
		expect(state.error).toContain("administrator");
		expect(state.error).not.toContain("secret");
		expect(fetchMock).toHaveBeenCalledTimes(2);
	});
});
