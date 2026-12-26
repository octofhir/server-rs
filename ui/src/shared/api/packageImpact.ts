import { isRecord } from "./guards";
import type { PackageImpactJob } from "./types";

function invalid(): never {
	throw new Error("Invalid package impact response");
}

function count(value: unknown): number {
	return typeof value === "number" && Number.isSafeInteger(value) && value >= 0 ? value : invalid();
}

// Project only the fields displayed by the console. Never retain free text, including job errors.
export function readImpactJob(data: unknown, expectedId?: string): PackageImpactJob {
	if (!isRecord(data) || !isRecord(data.summary) || !Array.isArray(data.affected)) return invalid();
	const { id, status, summary, truncated, reportsTruncated, graphDigest } = data;
	if (
		typeof id !== "string" ||
		!/^[\w-]+$/.test(id) ||
		(expectedId && id !== expectedId) ||
		(status !== "queued" &&
			status !== "running" &&
			status !== "completed" &&
			status !== "failed" &&
			status !== "cancelled") ||
		typeof truncated !== "boolean" ||
		typeof reportsTruncated !== "boolean"
	)
		return invalid();

	return {
		id,
		status,
		truncated,
		reportsTruncated,
		graphDigest:
			status === "completed" && typeof graphDigest === "string" && /^(?:sha256:)?[a-f0-9]{64}$/i.test(graphDigest)
				? graphDigest
				: undefined,
		summary: {
			total: count(summary.total),
			previouslyValid: count(summary.previouslyValid),
			newlyInvalid: count(summary.newlyInvalid),
			newlyValid: count(summary.newlyValid),
			unchangedValid: count(summary.unchangedValid),
			unchangedInvalid: count(summary.unchangedInvalid),
			unresolved: count(summary.unresolved),
		},
		affected: data.affected.slice(0, 100).map((row) => {
			if (
				!isRecord(row) ||
				typeof row.id !== "string" ||
				!/^[A-Za-z0-9.-]{1,64}$/.test(row.id) ||
				(row.status !== "newly_invalid" && row.status !== "unresolved") ||
				!Array.isArray(row.issues)
			)
				return invalid();
			return {
				id: row.id,
				status: row.status,
				issues: row.issues.flatMap((issue) => {
					if (
						!isRecord(issue) ||
						typeof issue.code !== "string" ||
						!/^[\w.-]+$/.test(issue.code) ||
						!Array.isArray(issue.path)
					)
						return [];
					const structural =
						issue.path.length <= 32 &&
						issue.path.every((part) =>
							typeof part === "number"
								? Number.isSafeInteger(part) && part >= 0
								: typeof part === "string" && /^[\w?[\]]{1,128}$/.test(part),
						);
					const side: "before" | "after" | undefined =
						issue.side === "before" || issue.side === "after" ? issue.side : undefined;
					return [{ side, code: issue.code, path: structural ? issue.path : [] }];
				}),
			};
		}),
	};
}
