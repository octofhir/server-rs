import { Button, Select, TextInput } from "@octofhir/ui-kit";
import { useMutation, useQuery } from "@tanstack/react-query";
import { Play } from "lucide-react";
import { useState } from "react";
import { fhirClient, HttpError } from "@/shared/api/fhirClient";
import { isRecord } from "@/shared/api/guards";
import { useResourceTypes } from "@/shared/api/hooks";
import { ToolWorkspaceLayout } from "@/widgets/tool-workspace";
import classes from "./Hl7v2Page.module.css";

const SAMPLE_MESSAGE = [
  "MSH|^~\\&|REG|CLINIC|FHIR|LOCAL|202612110900||ADT^A08^ADT_A01|demo-1|P|2.5.1",
  "PID|1||demo-42^^^HOSP&1.2.3&ISO^MR||Sample^Alex||19920229|F",
].join("\n");

const SAMPLE_ORU = [
  "MSH|^~\\&|LAB|CLINIC|FHIR|LOCAL|202612110900||ORU^R01^ORU_R01|oru-demo-1|P|2.5.1",
  "PID|1||demo-42^^^HOSP&1.2.3&ISO^MR||Sample^Alex",
  ["OBR", "1", "", "order-demo", "24323-8^Metabolic panel^LN", "", "", "20261211090000+0000", ...Array(17).fill(""), "F"].join("|"),
  "OBX|1|NM|2823-3^Potassium^LN||4.5|mmol/L^millimoles per liter^UCUM|||||F",
  "OBX|2|ST|48767-8^Annotation comment^LN||Synthetic test result||||||F",
].join("\n");

const SAMPLE_MAP = `/// url = 'https://example.test/StructureMap/Er7ToBasic'
/// name = 'Er7ToBasic'
uses "http://octofhir.org/StructureDefinition/Hl7v2Message" alias Hl7v2Message as source
uses "http://hl7.org/fhir/StructureDefinition/Basic" alias Basic as target

group Main(source src : Hl7v2Message, target tgt : Basic) {
  src -> tgt.code = create('CodeableConcept') as code then {
    src -> code.text = 'HL7 v2 message' "set-code-text";
  } "assign-code";
  src.element as item where path = 'MSH-10.1.1' then {
    item.value as value -> tgt.id = value "set-id";
  } "message-id";
}`;

const MAPPINGS = [
  { value: "patient", label: "Built-in ADT to Patient" },
  { value: "oru", label: "Built-in ORU to DiagnosticReport and Observations" },
  { value: "auto", label: "Automatic from message header" },
  { value: "stored", label: "Server StructureMap" },
  { value: "inline", label: "Inline FML" },
];

function diagnostics(outcome: unknown): string[] {
  if (!isRecord(outcome) || !Array.isArray(outcome.issue)) return [];
  return outcome.issue.flatMap((issue) => {
    if (!isRecord(issue)) return [];
    const message = issue.diagnostics ?? (isRecord(issue.details) ? issue.details.text : undefined);
    return typeof message === "string" ? [message] : [];
  });
}

async function listMaps() {
  const bundle = await fhirClient.search("StructureMap", {
    _count: 100,
    _elements: "url,version,name,title",
  });
  const options = new Map<string, string>();
  for (const { resource } of bundle.entry ?? []) {
    if (!isRecord(resource) || typeof resource.url !== "string") continue;
    const version = typeof resource.version === "string" ? resource.version : "";
    const canonical = version ? `${resource.url}|${version}` : resource.url;
    const label = resource.title ?? resource.name ?? resource.url;
    options.set(canonical, version ? `${label} · ${version}` : String(label));
  }
  return [...options].map(([value, label]) => ({ value, label }));
}

export function Hl7v2Page() {
  const [mode, setMode] = useState("patient");
  const [message, setMessage] = useState(SAMPLE_MESSAGE);
  const [canonical, setCanonical] = useState("");
  const [fml, setFml] = useState(SAMPLE_MAP);
  const [target, setTarget] = useState<string | null>(null);
  const [namespace, setNamespace] = useState("");
  const [system, setSystem] = useState("");
  const { data: types = [] } = useResourceTypes();
  const maps = useQuery({
    queryKey: ["hl7v2", "structure-maps"],
    queryFn: listMaps,
    enabled: mode === "stored",
  });
  const run = useMutation({
    mutationFn: async (parameter: Record<string, string | boolean>[]) => {
      const response = await fhirClient.customRequest({
        method: "POST",
        url: "/fhir/$hl7v2-convert",
        data: { resourceType: "Parameters", parameter },
      });
      const result = response.data;
      if (!isRecord(result) || result.resourceType !== "Parameters" || !Array.isArray(result.parameter)) {
        throw new Error("The server returned an unexpected conversion result.");
      }
      const returned = result.parameter.find((item) => isRecord(item) && item.name === "return");
      const outcome = result.parameter.find((item) => isRecord(item) && item.name === "outcome");
      const mapping = result.parameter.find((item) => isRecord(item) && item.name === "mapping");
      if (!isRecord(returned?.resource) || typeof returned.resource.resourceType !== "string") {
        throw new Error("The conversion returned no FHIR resource.");
      }
      return {
        resource: returned.resource,
        resourceType: returned.resource.resourceType,
        mapping: typeof mapping?.valueCanonical === "string" ? mapping.valueCanonical : undefined,
        issues: diagnostics(outcome?.resource),
      };
    },
  });
  const errors = run.error instanceof HttpError ? diagnostics(run.error.response.data) : [];
  const builtIn = mode === "patient" || mode === "oru";
  const incomplete = !message.trim()
    || (mode === "stored" && !canonical.trim())
    || (mode === "inline" && !fml.trim())
    || (builtIn && Boolean(namespace.trim()) !== Boolean(system.trim()));

  function convert() {
    const parameter: Record<string, string | boolean>[] = [{ name: "message", valueString: message }];
    if (builtIn) {
      parameter.push({ name: "target", valueCode: mode === "oru" ? "Bundle" : "Patient" });
      if (namespace.trim() && system.trim()) {
        parameter.push(
          { name: "namespace", valueString: namespace.trim() },
          { name: "identifierSystem", valueUri: system.trim() },
        );
      }
    } else {
      if (mode === "auto") {
        parameter.push({ name: "auto", valueBoolean: true });
      } else if (mode === "stored") {
        parameter.push({ name: "source", valueCanonical: canonical.trim() });
      } else {
        parameter.push({ name: "srcMap", valueString: fml });
      }
      if (target) parameter.push({ name: "target", valueCode: target });
    }
    run.mutate(parameter);
  }

  return (
    <ToolWorkspaceLayout title="HL7 v2" description="Convert an ER7 message to FHIR with a mapping of your choice.">
      <div className={classes.workspace}>
        <form className={classes.panel} onSubmit={(event) => {
          event.preventDefault();
          if (!incomplete && !run.isPending) convert();
        }}>
          <Select
            label="Mapping"
            data={MAPPINGS}
            value={mode}
            onChange={(value) => {
              if (!value || value === mode) return;
              if (message === SAMPLE_MESSAGE || message === SAMPLE_ORU) {
                setMessage(value === "oru" ? SAMPLE_ORU : SAMPLE_MESSAGE);
              }
              setMode(value);
              setTarget(value === "inline" ? "Basic" : null);
              run.reset();
            }}
            disabled={run.isPending}
          />
          {builtIn ? (
            <div className={classes.fields}>
              <TextInput label="Assigning authority namespace" value={namespace} onChange={setNamespace} placeholder="Optional" />
              <TextInput label="Identifier system URI" value={system} onChange={setSystem} placeholder="Optional" />
            </div>
          ) : (
            <Select
              label="Expected output type"
              placeholder={mode === "auto" ? "Use the configured output type" : "Use the type declared by the map"}
              value={target}
              data={[...new Set(["Basic", "Bundle", "Observation", "Patient", ...types])].sort()}
              onChange={setTarget}
              searchable
              clearable
            />
          )}
          {mode === "stored" && (
            <>
              {!!maps.data?.length && (
                <Select
                  label="Choose a stored map"
                  data={maps.data}
                  value={maps.data.some(({ value }) => value === canonical) ? canonical : null}
                  onChange={(value) => setCanonical(value ?? "")}
                  searchable
                />
              )}
              <TextInput
                label="Map canonical URL"
                value={canonical}
                onChange={setCanonical}
                placeholder="https://example.test/StructureMap/MyMap|1.0"
              />
            </>
          )}
          <label className={classes.editor}>
            ER7 message
            <textarea value={message} onChange={(event) => setMessage(event.target.value)} rows={5} spellCheck={false} />
          </label>
          {mode === "inline" && (
            <label className={classes.editor}>
              FML mapping
              <textarea value={fml} onChange={(event) => setFml(event.target.value)} rows={12} spellCheck={false} />
            </label>
          )}
          <div className={classes.actions}>
            <Button type="button" size="sm" variant="subtle" onClick={() => setMessage(mode === "oru" ? SAMPLE_ORU : SAMPLE_MESSAGE)}>Load sample message</Button>
            <Button type="submit" size="sm" disabled={incomplete} loading={run.isPending}>
              <Button.Icon side="left"><Play size={14} /></Button.Icon>
              Convert
            </Button>
          </div>
        </form>
        <section className={classes.panel} aria-label="Conversion result" aria-busy={run.isPending}>
          <h2 className={classes.title}>{run.data?.resourceType ?? "Result"}</h2>
          {run.isError && (
            <ul className={classes.errors} role="alert">
              {(errors.length ? errors : [run.error.message]).map((error, index) => <li key={index}>{error}</li>)}
            </ul>
          )}
          {run.data ? (
            <>
              {run.data.mapping && (
                <p className={classes.notices}>Mapping <code>{run.data.mapping}</code></p>
              )}
              {!!run.data.issues.length && (
                <ul className={classes.notices}>
                  {run.data.issues.map((issue, index) => <li key={index}>{issue}</li>)}
                </ul>
              )}
              <pre className={classes.output}>{JSON.stringify(run.data.resource, null, 2)}</pre>
            </>
          ) : !run.isError && (
            <p className={classes.empty} role="status">
              {run.isPending ? "Converting…" : "Run a conversion to see the FHIR JSON."}
            </p>
          )}
        </section>
      </div>
    </ToolWorkspaceLayout>
  );
}
