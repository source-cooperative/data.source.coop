/**
 * The AWS resources the data proxy signs its OIDC assertions with (ADR-006).
 *
 * - One asymmetric KMS key per environment (`alias/data-proxy-oidc-<key>`).
 *   The private key never leaves KMS.
 * - The IAM OIDC provider for Cloudflare's federated issuer, which the
 *   Worker's `OIDC_KMS` binding authenticates with. It exists once per
 *   account, so every environment shares this stack.
 * - One role per signer (`data-proxy-oidc-signer-<signer>`). It may only call
 *   `kms:Sign` on its environment's key, and only the Worker whose subject it
 *   names may assume it.
 *
 * Context (cdk.json): `subject` is `worker:<WORKER_ID>`, the Worker's
 * immutable script ID. Only `preview` uses a wildcard: each PR preview is its
 * own Worker, so its role trusts any Worker in the Cloudflare account and can
 * sign only with the staging key.
 */
import * as cdk from "aws-cdk-lib";
import * as iam from "aws-cdk-lib/aws-iam";
import * as kms from "aws-cdk-lib/aws-kms";

const app = new cdk.App();
const accountId: string = app.node.getContext("cloudflareAccountId");
const keyNames: string[] = app.node.getContext("keys");
const signers: Record<string, { key: string; subject: string }> =
  app.node.getContext("signers");

const stack = new cdk.Stack(app, "DataProxyOidcSigning", {
  env: { account: process.env.CDK_DEFAULT_ACCOUNT, region: "us-west-2" },
  description: "KMS signing keys for the data proxy's OIDC assertions (ADR-006)",
});

const issuer = `oidc.cloudflare.com/accounts/${accountId}/federated`;
const provider = new iam.OidcProviderNative(stack, "CloudflareFederated", {
  url: `https://${issuer}`,
  clientIds: ["sts.amazonaws.com"],
});

const keys = Object.fromEntries(
  keyNames.map((name) => {
    const key = new kms.Key(stack, `Key-${name}`, {
      alias: `data-proxy-oidc-${name}`,
      description: `Signs the ${name} data proxy's OIDC assertions (RS256)`,
      keySpec: kms.KeySpec.RSA_2048,
      keyUsage: kms.KeyUsage.SIGN_VERIFY,
      // Relying parties trust this key's public half: never delete it with
      // the stack.
      removalPolicy: cdk.RemovalPolicy.RETAIN,
    });
    new cdk.CfnOutput(stack, `KeyArn-${name}`, { value: key.keyArn });
    return [name, key];
  }),
);

for (const [name, { key, subject }] of Object.entries(signers)) {
  if (!keys[key]) throw new Error(`signer ${name} names unknown key ${key}`);
  const role = new iam.Role(stack, `Signer-${name}`, {
    roleName: `data-proxy-oidc-signer-${name}`,
    description: `Lets ${subject} sign with the ${key} OIDC key`,
    assumedBy: new iam.WebIdentityPrincipal(provider.oidcProviderArn, {
      StringEquals: {
        [`${issuer}:aud`]: "sts.amazonaws.com",
        ...(subject.includes("*") ? {} : { [`${issuer}:sub`]: subject }),
      },
      ...(subject.includes("*") ? { StringLike: { [`${issuer}:sub`]: subject } } : {}),
      // Only a federated_credentials binding's token names the role it is
      // for, so this refuses tokens minted any other way.
      Bool: { "sts:RoleAuthorizedByIdp": "true" },
    }),
  });
  // Exactly kms:Sign: the grant* helpers would add more.
  role.addToPolicy(
    new iam.PolicyStatement({ actions: ["kms:Sign"], resources: [keys[key].keyArn] }),
  );
  new cdk.CfnOutput(stack, `RoleArn-${name}`, { value: role.roleArn });
}
