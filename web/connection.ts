export type Submission = {
  request_id: string;
  text: string;
  model: string | null;
  edit_turn: string | null;
};

export type PendingTurn = { text: string; previous: string[] };

export class SessionConnection {
  private source: EventSource | null = null;
  private readonly states = new Map<
    number,
    {
      inspect: number | null;
      receipt: Submission | null;
      failedRevision: { turn: string; text: string } | null;
      sending: Submission | null;
      waiting: PendingTurn | null;
    }
  >();

  state(id: number) {
    let state = this.states.get(id);
    if (!state) {
      const raw = sessionStorage.getItem("misakas." + id + ".submission");
      let receipt: Submission | null = null;
      if (raw) {
        try {
          receipt = JSON.parse(raw);
        } catch {
          sessionStorage.removeItem("misakas." + id + ".submission");
        }
      }
      state = {
        sending: null,
        waiting: null,
        inspect: null,
        receipt,
        failedRevision: null,
      };
      this.states.set(id, state);
    }
    return state;
  }

  open(id: number, update: (data: string) => void, disconnect: () => void) {
    this.source?.close();
    const source = new EventSource("/api/events?session=" + id);
    this.source = source;
    source.onmessage = ({ data }) => {
      if (this.source === source) update(data);
    };
    source.onerror = () => {
      if (this.source === source) disconnect();
    };
    return source;
  }

  receipt(id: number): Submission | null {
    return this.state(id).receipt;
  }

  remember(id: number, submission: Submission | null) {
    this.state(id).receipt = submission;
    const key = "misakas." + id + ".submission";
    if (submission) sessionStorage.setItem(key, JSON.stringify(submission));
    else sessionStorage.removeItem(key);
  }

  post(id: number, submission: Submission) {
    return fetch("/api/messages?session=" + id, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(submission),
    });
  }
}
