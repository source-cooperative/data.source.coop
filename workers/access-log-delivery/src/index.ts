import {
  DurableObject,
  WorkflowEntrypoint,
  type WorkflowEvent,
  type WorkflowStep,
} from "cloudflare:workers";

interface Env {
  DELIVERY: Workflow;
  CONTAINER: DurableObjectNamespace<DeliveryContainer>;
  CATALOG_URI: string;
  CATALOG_WAREHOUSE: string;
  CATALOG_TABLE: string;
  CATALOG_TOKEN: string;
  DELIVERY_BUCKET: string;
  R2_ENDPOINT: string;
  R2_ACCESS_KEY_ID: string;
  R2_SECRET_ACCESS_KEY: string;
}

/**
 * Runs `container/deliver.py`, which does the whole job (ADR-024): it reads the
 * marker, delivers what is new and writes the marker last.
 */
export class DeliveryContainer extends DurableObject<Env> {
  /** Resolves when the job exits, and throws if it fails. */
  async run(): Promise<void> {
    const container = this.ctx.container!;
    // A retry that finds the job still running waits for it instead of
    // starting a second one.
    if (!container.running) {
      const { DELIVERY, CONTAINER, ...env } = this.env;
      container.start({ enableInternet: true, env });
    }
    await container.monitor();
  }
}

// One step, not the ADR's three: the job is safe to repeat from the start, so
// separate retries would only save the reading of the marker.
export class Delivery extends WorkflowEntrypoint<Env> {
  async run(_event: WorkflowEvent<unknown>, step: WorkflowStep): Promise<void> {
    await step.do(
      "deliver",
      {
        retries: { limit: 5, delay: "5 minutes", backoff: "exponential" },
        timeout: "3 hours",
      },
      () => this.env.CONTAINER.getByName("delivery").run(),
    );
  }
}

export default {
  async scheduled(controller, env) {
    // The day names the run, so a repeated trigger starts nothing new.
    const id = new Date(controller.scheduledTime).toISOString().slice(0, 10);
    await env.DELIVERY.create({ id });
  },
} satisfies ExportedHandler<Env>;
