import { Button, TextInput } from "@octofhir/ui-kit";
import { useMutation } from "@tanstack/react-query";
import { type FormEvent, useState } from "react";
import { Link } from "react-router-dom";
import { fhirClient, HttpError } from "@/shared/api/fhirClient";
import { isRecord } from "@/shared/api/guards";
import { ToolWorkspaceLayout } from "@/widgets/tool-workspace";
import classes from "./PatientMatchPage.module.css";

interface Candidate {
  id: string;
  version: string;
  name: string;
  birthDate: string;
  identifiers: string;
}

function candidates(bundle: unknown): Candidate[] {
  if (!isRecord(bundle) || bundle.resourceType !== "Bundle") {
    throw new Error("The server returned an unexpected match response.");
  }
  if (!Array.isArray(bundle.entry)) return [];
  return bundle.entry.flatMap(({ resource }) => {
    if (!isRecord(resource) || resource.resourceType !== "Patient" ||
        typeof resource.id !== "string" || !isRecord(resource.meta) ||
        typeof resource.meta.versionId !== "string") return [];
    const name = Array.isArray(resource.name) ? resource.name.find(isRecord) : undefined;
    const given = Array.isArray(name?.given) ? name.given.join(" ") : "";
    const family = typeof name?.family === "string" ? name.family : "";
    const identifiers = Array.isArray(resource.identifier) ? resource.identifier.filter(isRecord) : [];
    return [{
      id: resource.id,
      version: resource.meta.versionId,
      name: String(name?.text ?? [given, family].filter(Boolean).join(" ")),
      birthDate: typeof resource.birthDate === "string" ? resource.birthDate : "",
      identifiers: identifiers.map(({ system, value }) => [system, value].filter(Boolean).join(" · ")).join(", "),
    }];
  });
}

function errorText(error: Error): string {
  if (error instanceof HttpError) {
    const response = error.response.data;
    if (isRecord(response) && Array.isArray(response.issue)) {
      const issue = response.issue.find(isRecord);
      if (typeof issue?.diagnostics === "string") return issue.diagnostics;
    }
  }
  return error.message;
}

export function PatientMatchPage() {
  const [given, setGiven] = useState("");
  const [family, setFamily] = useState("");
  const [birthDate, setBirthDate] = useState("");
  const [selected, setSelected] = useState<Candidate[]>([]);
  const [confirmed, setConfirmed] = useState(false);
  const search = useMutation({
    mutationFn: async (patient: Record<string, unknown>) => {
      const response = await fhirClient.customRequest({
        method: "POST", url: "/fhir/Patient/$match",
        data: {
          resourceType: "Parameters",
          parameter: [{ name: "resource", resource: patient }],
        },
      });
      return candidates(response.data);
    },
  });
  const link = useMutation({
    mutationFn: async ([left, right]: [Candidate, Candidate]) => {
      await fhirClient.customRequest({
        method: "POST", url: "/fhir/Patient/$link-patients",
        data: {
          resourceType: "Parameters",
          parameter: [
            { name: "left", valueReference: { reference: `Patient/${left.id}` } },
            { name: "right", valueReference: { reference: `Patient/${right.id}` } },
            { name: "leftVersion", valueId: left.version },
            { name: "rightVersion", valueId: right.version },
            { name: "confirmed", valueBoolean: true },
          ],
        },
      });
    },
    onSuccess: () => {
      setSelected([]);
      setConfirmed(false);
    },
  });

  function find(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    setSelected([]);
    setConfirmed(false);
    link.reset();
    search.mutate({
      resourceType: "Patient",
      name: [{ given: [given.trim()], family: family.trim() }],
      birthDate,
    });
  }

  function select(candidate: Candidate, checked: boolean) {
    setConfirmed(false);
    link.reset();
    setSelected((rows) => checked ? [...rows, candidate] : rows.filter(({ id }) => id !== candidate.id));
  }

  const error = search.error ?? link.error;
  return (
    <ToolWorkspaceLayout title="Patient matches" description="Find and review records before confirming a patient link.">
      <div className={classes.workspace}>
        <form className={classes.filters} onSubmit={find}>
          <TextInput label="Given name" value={given} onChange={setGiven} />
          <TextInput label="Family name" value={family} onChange={setFamily} />
          <TextInput label="Birth date" type="date" value={birthDate} onChange={setBirthDate} />
          <Button type="submit" loading={search.isPending} disabled={!given.trim() || !family.trim() || !birthDate || link.isPending}>
            Find candidates
          </Button>
        </form>
        {error && <p role="alert">{errorText(error)}</p>}
        {link.isSuccess && <p role="status">Patient records linked.</p>}
        {search.data?.length === 0 && <p role="status">No visible candidates found.</p>}
        {!!search.data?.length && (
          <>
            <table className={classes.results}>
              <thead><tr><th>Select</th><th>Patient</th><th>Birth date</th><th>Identifiers</th></tr></thead>
              <tbody>
                {search.data.map((row) => {
                  const checked = selected.some(({ id }) => id === row.id);
                  return (
                    <tr key={row.id}>
                      <td>
                        <input type="checkbox" checked={checked}
                          disabled={link.isPending || link.isSuccess || (!checked && selected.length >= 2)}
                          aria-label={`Select Patient ${row.id}`}
                          onChange={(event) => select(row, event.target.checked)}
                        />
                      </td>
                      <td><Link to={`/resources/Patient/${encodeURIComponent(row.id)}`}>{row.name || row.id}</Link><br /><code>{row.id}</code></td>
                      <td>{row.birthDate}</td><td>{row.identifiers}</td>
                    </tr>
                  );
                })}
              </tbody>
            </table>
            {selected.length === 2 && (
              <div className={classes.confirmation}>
                <label>
                  <input type="checkbox" checked={confirmed} onChange={(event) => setConfirmed(event.target.checked)} />
                  I verified that these records represent the same patient.
                </label>
                <Button disabled={!confirmed} loading={link.isPending} onClick={() => link.mutate([selected[0], selected[1]])}>
                  Link records
                </Button>
              </div>
            )}
          </>
        )}
      </div>
    </ToolWorkspaceLayout>
  );
}
