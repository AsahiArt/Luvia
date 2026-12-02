package tech.asahiart.luvia.internal.uhp

import tech.asahiart.luvia.ReviewNote
import tech.asahiart.luvia.ReviewNoteDelivery
import tech.asahiart.luvia.ReviewNoteState
import tech.asahiart.luvia.Task
import tech.asahiart.luvia.TaskStatus
import tech.asahiart.luvia.TaskSummary
import tech.asahiart.luvia.UnconfirmedKind

/**
 * ADR 0003: a lost mutation stays Unconfirmed until a later read shows the
 * expected effect relative to the pre-send baseline. An unchanged read must
 * not clear it — that would re-enable the action and invite a second submit.
 */
internal data class AgentBaseline(
    val contentRevision: Long?,
    val text: String?,
)

internal fun agentMutationObserved(
    baseline: AgentBaseline,
    contentRevision: Long?,
    text: String?,
): Boolean {
    if (baseline.contentRevision == null && baseline.text == null) return false
    if (baseline.contentRevision != null && contentRevision != null) {
        return contentRevision > baseline.contentRevision
    }
    if (baseline.text != null && text != null) return text != baseline.text
    return false
}

internal data class ReviewBaseline(
    val kind: UnconfirmedKind,
    val notes: List<ReviewNote>,
    val noteId: String?,
    val body: String?,
    val file: String?,
    val sendTo: String?,
)

internal fun reviewMutationObserved(baseline: ReviewBaseline, notes: List<ReviewNote>): Boolean =
    when (baseline.kind) {
        UnconfirmedKind.SendNotes -> sendObserved(baseline, notes)
        UnconfirmedKind.AddReviewNote -> addNoteObserved(baseline, notes)
        UnconfirmedKind.ResolveReviewNote -> noteStateObserved(baseline, notes, ReviewNoteState.RESOLVED)
        UnconfirmedKind.ReopenReviewNote -> noteStateObserved(baseline, notes, ReviewNoteState.OPEN)
        UnconfirmedKind.RemoveReviewNote -> removeNoteObserved(baseline, notes)
        else -> false
    }

internal data class TaskBaseline(
    val kind: UnconfirmedKind,
    val taskId: String?,
    val revision: Long?,
    val status: TaskStatus?,
    val title: String?,
    val knownIds: Set<String>?,
)

internal data class TaskObservation(
    val task: Task? = null,
    val revision: Long? = null,
    val notFound: Boolean = false,
    val listed: List<TaskSummary>? = null,
)

internal fun taskMutationObserved(baseline: TaskBaseline, observation: TaskObservation): Boolean =
    when (baseline.kind) {
        UnconfirmedKind.AddTask -> addTaskObserved(baseline, observation)
        UnconfirmedKind.DeleteTask -> deleteTaskObserved(baseline, observation)
        UnconfirmedKind.CompleteTask -> completeObserved(baseline, observation)
        UnconfirmedKind.ClaimTask -> claimObserved(baseline, observation)
        UnconfirmedKind.RetryTask -> retryObserved(baseline, observation)
        else -> false
    }

private fun sendObserved(baseline: ReviewBaseline, notes: List<ReviewNote>): Boolean {
    val beforeById = baseline.notes.associateBy { it.id }
    return notes.any { note ->
        val previous = beforeById[note.id] ?: return@any false
        addedDeliveries(previous.deliveries, note.deliveries).any { delivery ->
            baseline.sendTo.isNullOrBlank() || delivery.target == baseline.sendTo
        }
    }
}

private fun addedDeliveries(
    before: List<ReviewNoteDelivery>,
    after: List<ReviewNoteDelivery>,
): List<ReviewNoteDelivery> {
    val remaining = before.toMutableList()
    val added = mutableListOf<ReviewNoteDelivery>()
    for (delivery in after) {
        val index = remaining.indexOfFirst {
            it.target == delivery.target && it.deliveredAtMs == delivery.deliveredAtMs
        }
        if (index >= 0) remaining.removeAt(index) else added += delivery
    }
    return added
}

private fun addNoteObserved(baseline: ReviewBaseline, notes: List<ReviewNote>): Boolean {
    val body = baseline.body ?: return false
    val beforeIds = baseline.notes.map { it.id }.toSet()
    return notes.any { note ->
        note.id !in beforeIds &&
            note.body == body &&
            (baseline.file == null || note.path == baseline.file)
    }
}

private fun noteStateObserved(
    baseline: ReviewBaseline,
    notes: List<ReviewNote>,
    target: ReviewNoteState,
): Boolean {
    val id = baseline.noteId ?: return false
    val before = baseline.notes.firstOrNull { it.id == id } ?: return false
    val after = notes.firstOrNull { it.id == id } ?: return false
    return before.state != target && after.state == target
}

private fun removeNoteObserved(baseline: ReviewBaseline, notes: List<ReviewNote>): Boolean {
    val id = baseline.noteId ?: return false
    if (baseline.notes.none { it.id == id }) return false
    return notes.none { it.id == id }
}

private fun addTaskObserved(baseline: TaskBaseline, observation: TaskObservation): Boolean {
    val title = baseline.title ?: return false
    val known = baseline.knownIds ?: return false
    val rows = observation.listed ?: return false
    return rows.any { it.id !in known && it.title == title }
}

private fun deleteTaskObserved(baseline: TaskBaseline, observation: TaskObservation): Boolean {
    if (observation.notFound) return true
    if (observation.task != null) return false
    val id = baseline.taskId ?: return false
    val known = baseline.knownIds ?: return false
    if (id !in known) return false
    val rows = observation.listed ?: return false
    return rows.none { it.id == id }
}

private fun completeObserved(baseline: TaskBaseline, observation: TaskObservation): Boolean {
    if (observation.notFound) return false
    val task = observation.task
    if (task != null) {
        if (baseline.taskId != null && task.id != baseline.taskId) return false
        if (revisionNotMoved(baseline.revision, observation.revision)) return false
        val reached = task.status == TaskStatus.Done ||
            (task.gate != null && task.status == TaskStatus.Running)
        if (!reached) return false
        if (baseline.revision != null && observation.revision != null) return true
        val before = baseline.status ?: return false
        return before != task.status
    }
    return listedStatus(baseline, observation, "done") { it != null && it != TaskStatus.Done }
}

private fun claimObserved(baseline: TaskBaseline, observation: TaskObservation): Boolean {
    if (observation.notFound) return false
    val task = observation.task
    if (task != null) {
        if (baseline.taskId != null && task.id != baseline.taskId) return false
        if (revisionNotMoved(baseline.revision, observation.revision)) return false
        if (task.status != TaskStatus.Claimed) return false
        if (baseline.revision != null && observation.revision != null) return true
        val before = baseline.status ?: return false
        return before != TaskStatus.Claimed
    }
    return listedStatus(baseline, observation, "claimed") { it != null && it != TaskStatus.Claimed }
}

private fun retryObserved(baseline: TaskBaseline, observation: TaskObservation): Boolean {
    if (observation.notFound) return false
    if (!retryable(baseline.status)) return false
    val task = observation.task
    if (task != null) {
        if (baseline.taskId != null && task.id != baseline.taskId) return false
        if (revisionNotMoved(baseline.revision, observation.revision)) return false
        return task.status == TaskStatus.Queued
    }
    return listedStatus(baseline, observation, "queued") { retryable(it) }
}

private fun listedStatus(
    baseline: TaskBaseline,
    observation: TaskObservation,
    wire: String,
    baselineOk: (TaskStatus?) -> Boolean,
): Boolean {
    if (revisionNotMoved(baseline.revision, observation.revision)) return false
    if (!baselineOk(baseline.status)) return false
    val rows = observation.listed ?: return false
    val id = baseline.taskId ?: return false
    return rows.firstOrNull { it.id == id }?.status == wire
}

private fun revisionNotMoved(baseline: Long?, observed: Long?): Boolean =
    baseline != null && observed != null && observed <= baseline

private fun retryable(status: TaskStatus?): Boolean =
    status == TaskStatus.Done ||
        status == TaskStatus.Failed ||
        status == TaskStatus.Review ||
        status == TaskStatus.Blocked
