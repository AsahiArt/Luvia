package tech.asahiart.luvia.internal.uhp

import tech.asahiart.luvia.Failure
import tech.asahiart.luvia.HostUhpState
import tech.asahiart.luvia.LuviaSession
import tech.asahiart.luvia.Outcome
import tech.asahiart.luvia.Task
import tech.asahiart.luvia.TaskMutationResult
import tech.asahiart.luvia.TaskStatus
import tech.asahiart.luvia.TaskSummary
import tech.asahiart.luvia.internal.parseTaskStatus
import tech.asahiart.luvia.UhpMethods
import tech.asahiart.luvia.UnconfirmedKind
import tech.asahiart.luvia.claimTask
import tech.asahiart.luvia.deleteTask
import tech.asahiart.luvia.isLostMutation
import tech.asahiart.luvia.userMessage

internal class TaskBoard(private val ctx: UhpContext) {
    private var listedTasks: List<TaskSummary>? = null
    private var taskBaseline: TaskBaseline? = null

    fun load() {
        ctx.launch { refresh() }
    }

    fun setShowAdd(show: Boolean) {
        ctx.update {
            it.copy(
                tasks =
                    when {
                        show -> it.tasks.copy(showAdd = true)
                        else -> it.tasks.copy(showAdd = false, addTitle = "", addPaths = "")
                    },
            )
        }
    }

    fun setCompleteId(id: String?) {
        ctx.update { it.copy(tasks = it.tasks.copy(completeId = id)) }
    }

    fun setDeleteId(id: String?) {
        ctx.update { it.copy(tasks = it.tasks.copy(deleteId = id)) }
    }

    fun setAddDraft(title: String, paths: String) {
        ctx.update { it.copy(tasks = it.tasks.copy(addTitle = title, addPaths = paths)) }
    }

    fun add(title: String, paths: List<String>) {
        val session = ctx.session() ?: return
        val state = ctx.value()
        if (!state.canMutate || state.tasks.mutating || state.tasks.unconfirmed != null) return
        if (!session.supports(UhpMethods.TASK_ADD)) return
        val trimmed = title.trim()
        if (trimmed.isEmpty()) return
        ctx.update { it.copy(tasks = it.tasks.copy(mutating = true, errorText = null, boardChanged = false)) }
        ctx.launch {
            val current = ctx.value()
            val ifRevision = current.tasks.boardRevision
            val baseline =
                taskBaseline(
                    kind = UnconfirmedKind.AddTask,
                    taskId = null,
                    revision = ifRevision,
                    status = null,
                    title = trimmed,
                )
            when (
                val result =
                    session.addTask(
                        title = trimmed,
                        paths = paths,
                        ifRevision = ifRevision,
                        workspaceId = activeWorkspaceId(current),
                    )
            ) {
                is Outcome.Ok -> {
                    taskBaseline = null
                    val task = result.value.task
                    ctx.update { current ->
                        val revisions =
                            current.tasks.revisions +
                                (task.id to (result.value.revision ?: current.tasks.revisions[task.id] ?: 0L))
                        current.copy(
                            tasks = current.tasks.copy(
                                mutating = false,
                                unconfirmed = null,
                                boardRevision = result.value.revision ?: current.tasks.boardRevision,
                                revisions = revisions,
                                showAdd = false,
                                addTitle = "",
                                addPaths = "",
                            ),
                        )
                    }
                    refresh()
                }
                is Outcome.Err -> applyMutationFailure(UnconfirmedKind.AddTask, null, result.failure, baseline)
            }
        }
    }

    fun complete(taskId: String) {
        val session = ctx.session() ?: return
        val state = ctx.value()
        if (!state.canMutate || state.tasks.mutating || state.tasks.unconfirmed != null) return
        if (!session.supports(UhpMethods.TASK_DONE)) return
        ctx.update { it.copy(tasks = it.tasks.copy(mutating = true, errorText = null, boardChanged = false)) }
        ctx.launch {
            var ifRevision = ctx.value().tasks.revisions[taskId]
            var baselineStatus = listedTaskStatus(taskId)
            if (ifRevision == null && session.supports(UhpMethods.TASK_GET)) {
                when (val got = session.getTask(taskId)) {
                    is Outcome.Ok -> {
                        ifRevision = got.value.revision
                        baselineStatus = got.value.task.status
                        ctx.update { current ->
                            current.copy(
                                tasks = current.tasks.copy(
                                    boardRevision = got.value.revision ?: current.tasks.boardRevision,
                                    revisions = current.tasks.revisions + (taskId to (got.value.revision ?: 0L)),
                                ),
                            )
                        }
                    }
                    is Outcome.Err -> {
                        // The read failed before the write. Do not lock Unconfirmed; the user may retry.
                        ctx.update {
                            it.copy(
                                tasks = it.tasks.copy(mutating = false, errorText = got.failure.userMessage()),
                            )
                        }
                        return@launch
                    }
                }
            }
            val baseline =
                taskBaseline(
                    kind = UnconfirmedKind.CompleteTask,
                    taskId = taskId,
                    revision = ifRevision,
                    status = baselineStatus,
                )
            when (val result = session.completeTask(taskId, ifRevision)) {
                is Outcome.Ok -> {
                    taskBaseline = null
                    ctx.update { current ->
                        current.copy(
                            tasks = current.tasks.copy(
                                mutating = false,
                                unconfirmed = null,
                                unconfirmedTaskId = null,
                                boardRevision = result.value.revision ?: current.tasks.boardRevision,
                                completeId = null,
                                revisions = current.tasks.revisions +
                                    (taskId to (result.value.revision ?: current.tasks.revisions[taskId] ?: 0L)),
                            ),
                        )
                    }
                    refresh()
                }
                is Outcome.Err ->
                    applyMutationFailure(UnconfirmedKind.CompleteTask, taskId, result.failure, baseline)
            }
        }
    }

    fun retry(taskId: String) {
        val session = ctx.session() ?: return
        val state = ctx.value()
        if (!state.canMutate || state.tasks.mutating || state.tasks.unconfirmed != null) return
        if (!session.supports(UhpMethods.TASK_RETRY)) return
        ctx.update { it.copy(tasks = it.tasks.copy(mutating = true, errorText = null, boardChanged = false)) }
        ctx.launch {
            val baseline =
                taskBaseline(
                    kind = UnconfirmedKind.RetryTask,
                    taskId = taskId,
                    revision = ctx.value().tasks.revisions[taskId],
                    status = listedTaskStatus(taskId),
                )
            when (
                val result =
                    session.retryTask(taskId, workspaceId = activeWorkspaceId(ctx.value()))
            ) {
                is Outcome.Ok -> {
                    taskBaseline = null
                    ctx.update { current ->
                        current.copy(
                            tasks = current.tasks.copy(
                                mutating = false,
                                unconfirmed = null,
                                unconfirmedTaskId = null,
                                boardRevision = result.value.revision ?: current.tasks.boardRevision,
                                revisions = current.tasks.revisions +
                                    (taskId to (result.value.revision ?: current.tasks.revisions[taskId] ?: 0L)),
                            ),
                        )
                    }
                    refresh()
                }
                is Outcome.Err -> applyMutationFailure(UnconfirmedKind.RetryTask, taskId, result.failure, baseline)
            }
        }
    }


    fun claim(taskId: String) {
        mutate(taskId, UhpMethods.TASK_CLAIM, UnconfirmedKind.ClaimTask) { session, ifRevision ->
            session.claimTask(taskId, ifRevision = ifRevision)
        }
    }

    fun delete(taskId: String) {
        mutate(taskId, UhpMethods.TASK_DELETE, UnconfirmedKind.DeleteTask) { session, ifRevision ->
            session.deleteTask(taskId, ifRevision = ifRevision)
        }
    }

    fun check() {
        val taskId = ctx.value().tasks.unconfirmedTaskId
        val pending = ctx.value().tasks.unconfirmed
        val baseline = taskBaseline
        ctx.launch {
            val session = ctx.session()
            if (session == null) {
                ctx.update {
                    it.copy(connected = false, tasks = it.tasks.copy(errorText = NOT_CONNECTED))
                }
                return@launch
            }
            val canGet = taskId != null && session.supports(UhpMethods.TASK_GET)
            val canList = session.supports(UhpMethods.TASK_LIST)
            if (pending != null && !canGet && !canList) {
                val message =
                    if (taskId != null) {
                        "The host does not support task.get or task.list."
                    } else {
                        "The host does not support task.list."
                    }
                ctx.update { it.copy(tasks = it.tasks.copy(errorText = message)) }
                return@launch
            }
            var notFound = false
            var fetched: Task? = null
            var fetchedRevision: Long? = null
            var getFailed = false
            if (canGet && taskId != null) {
                when (val got = session.getTask(taskId)) {
                    is Outcome.Ok -> {
                        fetched = got.value.task
                        fetchedRevision = got.value.revision
                        ctx.update { current ->
                            current.copy(
                                tasks = current.tasks.copy(
                                    boardRevision = got.value.revision ?: current.tasks.boardRevision,
                                    revisions = current.tasks.revisions + (taskId to (got.value.revision ?: 0L)),
                                ),
                            )
                        }
                    }
                    is Outcome.Err ->
                        if (got.failure is Failure.NotFound) {
                            notFound = true
                        } else {
                            getFailed = true
                            ctx.update { it.copy(tasks = it.tasks.copy(errorText = got.failure.userMessage())) }
                        }
                }
            }
            val listed = refresh(preserveUserState = getFailed)
            if (pending == null || baseline == null) return@launch
            if (ctx.value().tasks.unconfirmed != pending) return@launch
            val observed =
                taskMutationObserved(
                    baseline,
                    TaskObservation(
                        task = fetched,
                        revision = fetchedRevision,
                        notFound = notFound,
                        listed = if (listed) listedTasks else null,
                    ),
                )
            if (!observed) return@launch
            taskBaseline = null
            ctx.update {
                if (it.tasks.unconfirmed != pending) it
                else {
                    it.copy(
                        tasks = it.tasks.copy(
                            unconfirmed = null,
                            unconfirmedTaskId = null,
                            mutating = false,
                            errorText = null,
                        ),
                    )
                }
            }
        }
    }

    private fun mutate(
        taskId: String,
        method: String,
        kind: UnconfirmedKind,
        call: suspend (LuviaSession, Long?) -> Outcome<TaskMutationResult>,
    ) {
        val session = ctx.session() ?: return
        val state = ctx.value()
        if (!state.canMutate || state.tasks.mutating || state.tasks.unconfirmed != null) return
        if (!session.supports(method)) return
        ctx.update { it.copy(tasks = it.tasks.copy(mutating = true, errorText = null, boardChanged = false)) }
        ctx.launch {
            var ifRevision = ctx.value().tasks.revisions[taskId]
            var baselineStatus = listedTaskStatus(taskId)
            if (ifRevision == null && session.supports(UhpMethods.TASK_GET)) {
                when (val got = session.getTask(taskId)) {
                    is Outcome.Ok -> {
                        ifRevision = got.value.revision
                        baselineStatus = got.value.task.status
                        ctx.update { current ->
                            current.copy(
                                tasks = current.tasks.copy(
                                    boardRevision = got.value.revision ?: current.tasks.boardRevision,
                                    revisions = current.tasks.revisions + (taskId to (got.value.revision ?: 0L)),
                                ),
                            )
                        }
                    }
                    is Outcome.Err -> {
                        ctx.update {
                            it.copy(
                                tasks = it.tasks.copy(mutating = false, errorText = got.failure.userMessage()),
                            )
                        }
                        return@launch
                    }
                }
            }
            val baseline = taskBaseline(kind, taskId, ifRevision, baselineStatus)
            when (val result = call(session, ifRevision)) {
                is Outcome.Ok -> {
                    taskBaseline = null
                    ctx.update { current ->
                        current.copy(
                            tasks = current.tasks.copy(
                                mutating = false,
                                unconfirmed = null,
                                unconfirmedTaskId = null,
                                boardRevision = result.value.revision ?: current.tasks.boardRevision,
                                deleteId = null,
                                revisions = current.tasks.revisions +
                                    (taskId to (result.value.revision ?: current.tasks.revisions[taskId] ?: 0L)),
                            ),
                        )
                    }
                    refresh()
                }
                is Outcome.Err -> applyMutationFailure(kind, taskId, result.failure, baseline)
            }
        }
    }

    private suspend fun refresh(preserveUserState: Boolean = false): Boolean {
        val session = ctx.session()
        if (session == null) {
            ctx.update {
                it.copy(connected = false, tasks = it.tasks.copy(loading = false, errorText = NOT_CONNECTED))
            }
            return false
        }
        if (!session.supports(UhpMethods.TASK_LIST)) return false
        ctx.update {
            it.copy(
                connected = true,
                tasks = it.tasks.copy(
                    loading = true,
                    errorText = if (preserveUserState) it.tasks.errorText else null,
                    boardChanged = if (preserveUserState) it.tasks.boardChanged else false,
                ),
            )
        }
        return when (val result = session.listTasks()) {
            is Outcome.Ok -> {
                listedTasks = result.value
                ctx.update { it.copy(tasks = it.tasks.copy(tasks = result.value, loading = false)) }
                true
            }
            is Outcome.Err -> {
                ctx.update { it.copy(tasks = it.tasks.copy(loading = false, errorText = result.failure.userMessage())) }
                false
            }
        }
    }

    /**
     * Stable workspace id of the focused workspace, from `agent.list` rows
     * (`workspace_id`, Luvus #264) or Mission rows. Null on single-project Hosts
     * or older Luvus; the server then falls back to its implicit project.
     */
    private fun activeWorkspaceId(state: HostUhpState): String? =
        tech.asahiart.luvia.internal.uhp.activeWorkspaceId(state)


    private fun listedTaskStatus(taskId: String): TaskStatus? =
        listedTasks?.firstOrNull { it.id == taskId }?.status?.let(::parseTaskStatus)

    private fun taskBaseline(
        kind: UnconfirmedKind,
        taskId: String?,
        revision: Long?,
        status: TaskStatus?,
        title: String? = null,
    ): TaskBaseline =
        TaskBaseline(
            kind = kind,
            taskId = taskId,
            revision = revision,
            status = status,
            title = title,
            knownIds = listedTasks?.map { it.id }?.toSet(),
        )

    private fun applyMutationFailure(
        kind: UnconfirmedKind,
        taskId: String?,
        failure: Failure,
        baseline: TaskBaseline,
    ) {
        if (failure is Failure.RevisionConflict) {
            taskBaseline = null
            ctx.update {
                val revisions =
                    if (taskId != null) {
                        it.tasks.revisions + (taskId to failure.actual)
                    } else {
                        it.tasks.revisions
                    }
                it.copy(
                    tasks = it.tasks.copy(
                        mutating = false,
                        boardChanged = true,
                        errorText = "Updated by someone else. Showing latest.",
                        boardRevision = failure.actual,
                        revisions = revisions,
                    ),
                )
            }
            ctx.launch { refresh(preserveUserState = true) }
            return
        }
        if (failure.isLostMutation()) {
            taskBaseline = baseline
            ctx.update {
                it.copy(
                    tasks = it.tasks.copy(
                        mutating = false,
                        unconfirmed = kind,
                        unconfirmedTaskId = taskId,
                        errorText = null,
                    ),
                )
            }
        } else {
            taskBaseline = null
            ctx.update {
                it.copy(tasks = it.tasks.copy(mutating = false, errorText = failure.userMessage()))
            }
        }
    }
}
