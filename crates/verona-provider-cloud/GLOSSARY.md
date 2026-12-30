# Glossary: verona-provider-cloud

Shared terms, including the four meanings of "provider", and the Types table
are in the [root glossary](../../GLOSSARY.md).

Words common to all adapters, such as lowering and extras key, are in the
[verona-provider glossary](../verona-provider/GLOSSARY.md).

## Terms

- **Deployment selector**: what picks the deployed model, which differs per
  cloud. Vertex uses `GcpProject` and `Location`. Azure uses `ResourceOrigin`
  and `DeploymentName`. `claude`
  (`crates/verona-catalog/src/bedrock.rs`) reads the Bedrock model id with
  `ModelIdParts`.
- **Bedrock model id**: `CanonicalRequest.model` for `Bedrock`
  (`crates/verona-provider-cloud/src/bedrock.rs`) is a catalog name such as
  `claude-sonnet-4-6`, a foundation id such as `anthropic.claude-sonnet-4-6`,
  or a cross-region inference profile such as
  `us.anthropic.claude-sonnet-4-6`. `claude`
  (`crates/verona-catalog/src/bedrock.rs`) maps it to a `Claude` with the
  exact `deployment` id for the Bedrock operation path and the `messages`
  model id for the catalog and lowering rules. A profile is never inferred or
  replaced.
- **Vertex project, location and publisher**: `Vertex::new(project, location)`
  (`crates/verona-provider-cloud/src/vertex.rs`) takes identifiers, never a
  URL. The private `Publisher`
  (`crates/verona-provider-cloud/src/vertex/endpoint.rs`) is `Claude` for a
  `claude-…` model id and `Gemini` for `gemini-…`; it picks the Messages or
  Gemini lowerer and the URL. One `vertex` adapter id therefore covers two
  wire dialects. The quota scope is `vertex/{project}`.
- **Azure resource and deployment**: `Azure::new(endpoint, deployment)`
  (`crates/verona-provider-cloud/src/azure.rs`) takes the resource origin
  as a checked `HttpEndpoint<TlsOrLoopback>` inside `ResourceOrigin`. Only
  loopback IP literals can use HTTP. The deployment name is the canonical
  model id, whatever model it serves, and `with_reasoning` says whether that
  model reasons. The adapter id
  is `azure.<namespace>.<deployment>`, where the namespace is
  `resource.<host>` or a loopback form, so each resource and deployment binds
  its own native content.
- **SDK credentials**: Bedrock uses the AWS SDK chain, Vertex Application
  Default Credentials, and Azure an API key or, with `with_developer_identity`
  or `with_credential`, a Microsoft Entra ID credential. With SDK credentials,
  pass `Credentials::None` at dispatch. Bedrock and Vertex have no
  `deployment_scope`, and Azure has none with an SDK identity, so their
  cooldowns stay local to the live registration. `Bedrock::from_config` turns
  off the AWS SDK's retries, so each dispatch makes at most one inference
  request.
