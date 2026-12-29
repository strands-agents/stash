"""Minimal LangGraph agent with Stash middleware."""

import os

from deepagents.backends import CompositeBackend, StateBackend
from deepagents.middleware.filesystem import FilesystemMiddleware
from langchain.agents import create_agent
from langchain_aws import ChatBedrockConverse
from stash_langgraph import LangGraphStash

model = ChatBedrockConverse(
    model_id=os.environ.get("BEDROCK_MODEL_ID", "us.amazon.nova-pro-v1:0")
)
configured_stash_route = os.environ["APP_STASH_ROUTE"]
stash = LangGraphStash(
    mount_name=os.environ.get("STASH_MOUNT_NAME", "langgraph-example"),
    virtual_workspace_root=configured_stash_route,
)
stash_route = stash.backend.virtual_workspace_root
backend = CompositeBackend(
    default=StateBackend(),
    routes={f"{stash_route.rstrip('/')}/": stash.backend},
)
agent = create_agent(
    model,
    middleware=[FilesystemMiddleware(backend=backend), stash],
)

response = agent.invoke(
    {
        "messages": [
            {
                "role": "user",
                "content": (
                    "Check Stash status, save a note that the LangGraph example "
                    "is working, and read the saved note."
                ),
            }
        ]
    },
    config={
        "configurable": {
            "thread_id": os.environ.get("LANGGRAPH_THREAD_ID", "session-123"),
            "actor_id": os.environ.get("LANGGRAPH_ACTOR_ID", "user-123"),
        }
    },
)
print(response["messages"][-1].content)
