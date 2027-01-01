import { useRef, useState } from "react";
import { Link } from "react-router-dom";

import { useCameras } from "../api/hooks";
import {
  faceImageUrl,
  useAssignFace,
  useCreatePerson,
  useDeleteFace,
  useEnrolPhoto,
  useFaces,
  useForgetPerson,
  usePeople,
  useRecognizePhoto,
  useRenamePerson,
  useUpdateWatch,
  useWatch,
  type FaceInfo,
  type Person,
  type RecognizedFace,
} from "../api/v2";
import { useToast } from "../components/toast";
import { Button, ConfirmDialog, Spinner } from "../components/ui";
import { IconClose, IconPerson, IconTrash } from "../icons";
import { fmtAgo } from "../lib/format";

const message = (err: unknown, fallback: string) => (err instanceof Error ? err.message : fallback);

/** A button that opens the file chooser and hands back the pictures chosen. */
function PhotoButton({
  label,
  busy,
  multiple,
  variant = "outline",
  onFiles,
}: {
  label: string;
  busy?: boolean;
  multiple?: boolean;
  variant?: "outline" | "primary" | "ghost";
  onFiles: (files: File[]) => void;
}) {
  const input = useRef<HTMLInputElement>(null);
  return (
    <>
      <input
        ref={input}
        type="file"
        accept="image/*"
        multiple={multiple}
        hidden
        aria-label={label}
        onChange={(e) => {
          const files = [...(e.target.files ?? [])];
          e.target.value = "";
          if (files.length > 0) onFiles(files);
        }}
      />
      <Button variant={variant} size="sm" disabled={busy} onClick={() => input.current?.click()}>
        {busy ? "Reading…" : label}
      </Button>
    </>
  );
}

/** A face nobody has named yet: say whose it is, or throw it away. */
function UnknownFace({ face, people, camera }: { face: FaceInfo; people: Person[]; camera: string }) {
  const assign = useAssignFace();
  const create = useCreatePerson();
  const remove = useDeleteFace();
  const toast = useToast();
  const [naming, setNaming] = useState(false);
  const [name, setName] = useState("");
  const busy = assign.isPending || create.isPending || remove.isPending;

  const give = async (personId: number, called: string) => {
    try {
      await assign.mutateAsync({ faceId: face.id, personId });
      toast.ok(`That is ${called}`);
    } catch (err) {
      toast.err(message(err, "Could not name the face"));
    }
  };
  const giveNew = async () => {
    const called = name.trim();
    if (!called) return;
    try {
      const person = await create.mutateAsync(called);
      await assign.mutateAsync({ faceId: face.id, personId: person.id });
      toast.ok(`${called} added`);
    } catch (err) {
      toast.err(message(err, "Could not add the person"));
    }
  };

  return (
    <div className="face-card">
      <img className="face-pic" src={faceImageUrl(face.id)} alt="A face nobody has named" loading="lazy" />
      <div className="face-meta mono">{camera || "uploaded"} · {fmtAgo(face.created_ts)}</div>
      {naming ? (
        <form className="face-name" onSubmit={(e) => { e.preventDefault(); void giveNew(); }}>
          <input className="tl-input" autoFocus value={name} placeholder="Their name" maxLength={80}
            aria-label="Name for this person" onChange={(e) => setName(e.target.value)} />
          <Button variant="primary" size="sm" type="submit" disabled={busy || !name.trim()}>Save</Button>
        </form>
      ) : (
        <select className="tl-select" value="" disabled={busy} aria-label="Who is this?"
          onChange={(e) => {
            const picked = e.target.value;
            if (picked === "new") setNaming(true);
            else if (picked) void give(Number(picked), people.find((p) => p.id === Number(picked))?.name ?? "them");
          }}>
          <option value="">Who is this?</option>
          {people.map((p) => <option key={p.id} value={p.id}>{p.name}</option>)}
          <option value="new">Someone new…</option>
        </select>
      )}
      <button className="face-drop" aria-label="Delete this face" title="Not someone to remember: delete"
        disabled={busy} onClick={() => remove.mutate(face.id, { onError: (err) => toast.err(message(err, "Could not delete")) })}>
        <IconClose size={14} />
      </button>
    </div>
  );
}

/** One enrolled person: their faces, more photos, a new name, or forgetting them. */
function PersonCard({ person }: { person: Person }) {
  const faces = useFaces(person.id).data ?? [];
  const rename = useRenamePerson();
  const forget = useForgetPerson();
  const enrol = useEnrolPhoto();
  const assign = useAssignFace();
  const toast = useToast();
  const [editing, setEditing] = useState(false);
  const [name, setName] = useState(person.name);
  const [confirming, setConfirming] = useState(false);

  const addPhotos = async (files: File[]) => {
    let added = 0;
    for (const file of files) {
      try {
        await enrol.mutateAsync({ personId: person.id, file });
        added += 1;
      } catch (err) {
        toast.err(`${file.name}: ${message(err, "could not be read")}`);
      }
    }
    if (added > 0) toast.ok(`${added} photo${added === 1 ? "" : "s"} added for ${person.name}`);
  };
  const saveName = async () => {
    const called = name.trim();
    if (!called || called === person.name) return setEditing(false);
    try {
      await rename.mutateAsync({ id: person.id, name: called });
      setEditing(false);
    } catch (err) {
      toast.err(message(err, "Could not rename"));
    }
  };

  return (
    <div className="panel person-card">
      <div className="person-head">
        {editing ? (
          <form className="face-name" onSubmit={(e) => { e.preventDefault(); void saveName(); }}>
            <input className="tl-input" autoFocus value={name} maxLength={80} aria-label="Name"
              onChange={(e) => setName(e.target.value)} />
            <Button variant="primary" size="sm" type="submit" disabled={rename.isPending}>Save</Button>
          </form>
        ) : (
          <button className="person-name" title="Rename" aria-label={`Rename ${person.name}`} onClick={() => { setName(person.name); setEditing(true); }}>
            {person.name}
          </button>
        )}
        <span className="person-facts mono">
          {person.faces} face{person.faces === 1 ? "" : "s"}
          {person.last_face_ts != null && ` · latest ${fmtAgo(person.last_face_ts)}`}
        </span>
      </div>
      {person.faces === 0 ? (
        <p className="person-hint">No photos yet, so they cannot be recognised. Add two or three where the face is clear and looking roughly at the camera.</p>
      ) : (
        <div className="person-faces">
          {faces.map((face) => (
            <span key={face.id} className="person-face">
              <img src={faceImageUrl(face.id)} alt={`A face of ${person.name}`} loading="lazy" />
              <button aria-label={`Not ${person.name}`} title={`Not ${person.name}: put it back with the unnamed faces`}
                onClick={() => assign.mutate({ faceId: face.id, personId: null }, { onError: (err) => toast.err(message(err, "Could not change")) })}>
                <IconClose size={11} />
              </button>
            </span>
          ))}
        </div>
      )}
      <div className="person-actions">
        <PhotoButton label="Add photos" multiple busy={enrol.isPending} onFiles={(files) => void addPhotos(files)} />
        <span className="grow" />
        <Button variant="ghost" size="sm" icon={<IconTrash size={14} />} onClick={() => setConfirming(true)}>Forget</Button>
      </div>
      <ConfirmDialog
        open={confirming}
        title={`Forget ${person.name}?`}
        body="Their name and every face kept for them are deleted from this node. Past events keep the name they were given."
        confirmLabel="Forget"
        onCancel={() => setConfirming(false)}
        onConfirm={() => {
          setConfirming(false);
          forget.mutate(person.id, {
            onSuccess: () => toast.ok(`${person.name} forgotten`),
            onError: (err) => toast.err(message(err, "Could not forget")),
          });
        }}
      />
    </div>
  );
}

/** Try a photo: who the node sees in it, without keeping anything. */
function TryPhoto() {
  const recognize = useRecognizePhoto();
  const [seen, setSeen] = useState<RecognizedFace[] | null>(null);
  const toast = useToast();
  const run = (files: File[]) =>
    recognize.mutate(files[0], {
      onSuccess: (reply) => (reply.ready ? setSeen(reply.faces) : toast.err("The face models are not ready yet")),
      onError: (err) => toast.err(message(err, "Could not read the picture")),
    });
  return (
    <div className="panel people-try">
      <div className="panel-title"><IconPerson size={16} /> Try a photo</div>
      <p className="ais-intro">See who this node recognises in a picture. Nothing from it is kept.</p>
      <PhotoButton label="Choose a photo" busy={recognize.isPending} onFiles={run} />
      {seen && (
        <div className="people-try-out">
          {seen.length === 0
            ? <span className="aiset-note">No face found. It needs a face at least about 30 pixels wide, looking roughly at the camera.</span>
            : seen.map((face, i) => (
              <span key={i} className={`event-person ${face.name ? "" : "is-unknown"}`}>
                {face.name ? `${face.name} · ${Math.round((face.similarity ?? 0) * 100)}% alike` : "Unknown person"}
              </span>
            ))}
        </div>
      )}
    </div>
  );
}

export function People() {
  const info = usePeople();
  const watch = useWatch().data;
  const updateWatch = useUpdateWatch();
  const create = useCreatePerson();
  const unknown = useFaces(info.data ? "unknown" : null).data ?? [];
  const toast = useToast();
  const [name, setName] = useState("");
  // A face is filed under its camera's id; people know cameras by name.
  const cameras = useCameras().data ?? [];
  const cameraName = (id: string) => cameras.find((c) => c.id === id)?.name ?? id;

  if (info.isLoading) return <div className="screen"><Spinner size={20} /></div>;
  const data = info.data;
  if (!data) {
    return (
      <div className="screen">
        <div className="empty">
          <div className="empty-ic"><IconPerson size={36} /></div>
          <div className="empty-title">People need TailCam 2</div>
          <div className="empty-sub">This node runs an earlier version, which does not recognise faces.</div>
        </div>
      </div>
    );
  }

  const { people, status } = data;
  const off = status.state === "off";
  const ready = status.state === "ready";
  const add = async () => {
    const called = name.trim();
    if (!called) return;
    try {
      await create.mutateAsync(called);
      setName("");
      toast.ok(`${called} added. Now add a few photos of them.`);
    } catch (err) {
      toast.err(message(err, "Could not add the person"));
    }
  };

  return (
    <div className="screen">
      <div className="screen-head">
        <div>
          <div className="kicker"><span className="kicker-rule" /><span className="microlabel lit">Recognition</span></div>
          <h1 className="screen-title">People</h1>
          <p className="screen-sub">
            {people.length} {people.length === 1 ? "person" : "people"} enrolled · {data.unknown} face{data.unknown === 1 ? "" : "s"} waiting for a name
          </p>
        </div>
      </div>

      <div className={`panel people-status ${ready ? "ok" : ""}`}>
        <span className={`ais-pipe-dot ${ready ? "ok" : status.state === "error" ? "warn" : ""}`} />
        <div className="ais-pipe-text">
          <b>{status.note}</b>
          {status.next_step && <span>{status.next_step}</span>}
          {watch && watch.recognize && !watch.enabled && (
            <span>
              Smart alerts are off, so the cameras&rsquo; events are not checked for faces yet.{" "}
              <Link to="/settings">Switch them on in Settings.</Link>
            </span>
          )}
          {!(ready && people.length > 0) && <span>Faces and names stay on this node. Nothing is sent anywhere.</span>}
        </div>
        {status.state === "downloading" && (
          <span className="people-progress mono">{Math.round(status.percent)}%</span>
        )}
        {off && watch && !watch.recognize && (
          <Button variant="primary" disabled={updateWatch.isPending}
            onClick={() => updateWatch.mutate({ recognize: true }, {
              onSuccess: () => toast.ok("Recognising people is on"),
              onError: (err) => toast.err(message(err, "Could not switch it on")),
            })}>
            Switch on
          </Button>
        )}
      </div>

      {data.unknown > 0 && (
        <>
          <div className="aiset-sub microlabel lit">Who is this? · seen by your cameras</div>
          <div className="face-grid">
            {unknown.map((face) => (
              <UnknownFace key={face.id} face={face} people={people} camera={cameraName(face.camera_id)} />
            ))}
          </div>
        </>
      )}

      <div className="aiset-sub microlabel lit">People this node knows</div>
      <form className="people-add" onSubmit={(e) => { e.preventDefault(); void add(); }}>
        <input className="tl-input" value={name} placeholder="Add a person: their name" maxLength={80}
          aria-label="New person's name" onChange={(e) => setName(e.target.value)} />
        <Button variant="primary" type="submit" disabled={create.isPending || !name.trim()}>Add person</Button>
      </form>
      {people.length === 0 ? (
        <p className="person-hint">
          Nobody yet. Add a person and a few photos of them, or wait for your cameras to see someone and name the face above.
        </p>
      ) : (
        <div className="people-grid">
          {people.map((person) => <PersonCard key={person.id} person={person} />)}
        </div>
      )}

      {!off && <TryPhoto />}
    </div>
  );
}
