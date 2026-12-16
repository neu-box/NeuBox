"""Ordinary command-task identity checks shared by HTTP and queue callers.

The Worker daemon and local maintenance actions run as root, but ordinary
command tasks must never use that privileged identity.  This is a deliberately
narrow guard: it checks the resolved account's real UID from the system user
database, so aliases whose ``pw_uid`` is 0 are rejected too.  It is not a new
authentication system and does not replace the trusted host-root policy enforced
by the sandbox BPF program.
"""

from __future__ import annotations

import pwd


class TaskUserError(ValueError):
    """Base class for ordinary-task user validation failures."""


class UnknownTaskUserError(TaskUserError):
    """The requested Linux account does not exist."""


class RootTaskUserError(TaskUserError):
    """The requested account resolves to privileged UID 0."""


def require_non_root_task_user(user_id: str, *, require_exists: bool = True) -> str:
    """Reject root-equivalent ordinary task users.

    ``require_exists=False`` keeps direct ``TaskQueue.submit`` callers from
    gaining a new "unknown user" policy while still rejecting every alias that
    resolves to UID 0.  The HTTP API uses the default and retains its existing
    unknown-user 400 response.
    """
    try:
        account = pwd.getpwnam(user_id)
    except KeyError as exc:
        if require_exists:
            raise UnknownTaskUserError(f'系统用户 {user_id} 不存在') from exc
        return user_id
    if account.pw_uid == 0:
        raise RootTaskUserError(
            '普通任务不允许以 root（UID 0）身份提交；'
            '节点维护请使用 neubox node 管理命令'
        )
    return user_id
