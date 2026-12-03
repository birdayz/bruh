"""Run with PYTHONPATH pointing to protoc's Python output for the pinned schema.
Synthetic schema-derived fixtures, not recordings of a live deployment.
"""
import json
from pathlib import Path
import ateapi_pb2 as api

metadata = dict(atespace="bruh", name="bruh-9f86d081884c-source",
                uid="00000000-0000-0000-0000-000000000001", version=7,
                create_time=dict(seconds=1700000000))
ref = dict(atespace="bruh", name=metadata["name"])
template_ref = dict(atespace="bruh", name="dev")
tag_ref = dict(atespace="bruh", name="bruh-9f86d081884c-base")
actor = api.Actor(metadata=metadata, actor_template=template_ref,
                  status=dict(state=api.ACTOR_STATE_RUNNING))
tag = api.Tag(metadata={**metadata, "name": tag_ref["name"]}, scope=1,
              source_actor=ref, status=dict(actor_template_uid=metadata["uid"],
              snapshot=dict(snapshot_uri="s3://private/fixture", content_scope=1,
                            actor_template_uid=metadata["uid"])))
template = api.ActorTemplate(metadata={**metadata, "name": "dev"},
    snapshot_config=dict(on_commit=1, on_pause=1, storage_location="s3://private/fixture"),
    containers=[dict(name="sandbox", image="example.invalid/sandbox@sha256:fixture")])
messages = {
    "actor": actor, "tag": tag, "template": template,
    "get_actor": api.GetActorRequest(actor=ref),
    "create_actor": api.CreateActorRequest(actor=api.Actor(
        metadata=dict(atespace="bruh", name=metadata["name"]),
        actor_template=template_ref, source_tag=tag_ref)),
    "resume_actor": api.ResumeActorResponse(actor=actor, resumed=True),
    "delete_actor": api.DeleteActorRequest(actor=ref, any_state=True,
        options=dict(uid=metadata["uid"], version=7)),
    "create_tag": api.CreateTagRequest(tag=api.Tag(metadata=dict(atespace="bruh", name=tag_ref["name"]),
        scope=1, source_actor=ref)),
    "delete_tag": api.DeleteTagRequest(tag=tag_ref, options=dict(uid=metadata["uid"], version=7)),
    "list_actors": api.ListActorsRequest(atespace="bruh", page_size=100, page_token="next"),
}
sizing_template = api.ActorTemplate()
sizing_template.CopyFrom(template)
sizing_template.resources.limits.extend([
    api.Limits(name="cpu", quantity="2"), api.Limits(name="memory", quantity="2Gi")])
sizing_template.sandbox_config.sandbox_class = api.SANDBOX_CLASS_MICROVM
messages["sizing_template"] = sizing_template
messages["create_web_egress"] = api.CreateActorEgressPolicyRequest(
    actor=ref, egress_policy=api.EgressPolicy(
        metadata=dict(atespace="bruh", name="default"), rules=[
            api.EgressRule(http=api.HTTPRule(hostnames=["*"], ports=api.Ports(numbers=[80]))),
            api.EgressRule(tls_passthrough=api.TLSPassthroughRule(hostnames=["*"], ports=api.Ports(numbers=[443]))),
        ]))
Path(__file__).with_name("wire.json").write_text(json.dumps(
    {name: message.SerializeToString(deterministic=True).hex() for name, message in messages.items()},
    indent=2) + "\n")
