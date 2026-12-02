package tech.asahiart.luvia

import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertNotNull
import kotlin.test.assertNull
import kotlin.test.assertTrue
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.test.advanceUntilIdle
import kotlinx.coroutines.test.runTest
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.buildJsonArray
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.jsonPrimitive
import kotlinx.serialization.json.put
import tech.asahiart.luvia.internal.FrameException
import tech.asahiart.luvia.internal.Methods
import tech.asahiart.luvia.internal.NdjsonFramer
import tech.asahiart.luvia.internal.UhpRequest
import tech.asahiart.luvia.internal.compactJson
import tech.asahiart.luvia.internal.decodeUhpRequest
import tech.asahiart.luvia.internal.parseObject
import tech.asahiart.luvia.internal.uhp.AgentBaseline
import tech.asahiart.luvia.internal.uhp.ReviewBaseline
import tech.asahiart.luvia.internal.uhp.TaskBaseline
import tech.asahiart.luvia.internal.uhp.TaskObservation
import tech.asahiart.luvia.internal.uhp.agentMutationObserved
import tech.asahiart.luvia.internal.uhp.reviewMutationObserved
import tech.asahiart.luvia.internal.uhp.taskMutationObserved
import tech.asahiart.luvia.support.ScriptedFactory

@OptIn(ExperimentalCoroutinesApi::class)
class UnconfirmedCheckTest {
    @Test
    fun agentUnchangedReadDoesNotConfirm() {
        val baseline = AgentBaseline(contentRevision = 11, text = "before")
        assertFalse(agentMutationObserved(baseline, contentRevision = 11, text = "before"))
        assertFalse(agentMutationObserved(baseline, contentRevision = 11, text = "rewritten without a new revision"))
        assertFalse(agentMutationObserved(AgentBaseline(contentRevision = null, text = "before"), null, "before"))
        assertFalse(agentMutationObserved(AgentBaseline(contentRevision = null, text = null), 14, "after"))
    }

    @Test
    fun agentObservationConfirmsOnlyPastBaseline() {
        val baseline = AgentBaseline(contentRevision = 11, text = "before")
        assertTrue(agentMutationObserved(baseline, contentRevision = 14, text = "before\nship it"))
        assertTrue(agentMutationObserved(AgentBaseline(null, "before"), null, "before\nship it"))
    }

    @Test
    fun reviewSendUnchangedDeliveriesDoNotConfirm() {
        val note = note("n1")
        val baseline = reviewBaseline(UnconfirmedKind.SendNotes, notes = listOf(note), sendTo = "7")
        assertFalse(reviewMutationObserved(baseline, listOf(note)))
        val other =
            note.copy(
                deliveries = listOf(ReviewNoteDelivery(target = "other", deliveredAtMs = 10)),
            )
        assertFalse(reviewMutationObserved(baseline, listOf(other)))
    }

    @Test
    fun reviewSendConfirmsOnlyANewDeliveryToTheTarget() {
        val note = note("n1")
        val baseline = reviewBaseline(UnconfirmedKind.SendNotes, notes = listOf(note), sendTo = "7")
        val delivered =
            note.copy(deliveries = listOf(ReviewNoteDelivery(target = "7", deliveredAtMs = 10)))
        assertTrue(reviewMutationObserved(baseline, listOf(delivered)))
    }

    @Test
    fun reviewNoteMutationsIgnoreUnchangedReads() {
        val open = note("n1", state = ReviewNoteState.OPEN)
        val resolved = open.copy(state = ReviewNoteState.RESOLVED)
        assertFalse(
            reviewMutationObserved(
                reviewBaseline(UnconfirmedKind.AddReviewNote, notes = listOf(open), body = "check this", file = "file.txt"),
                listOf(open),
            ),
        )
        assertTrue(
            reviewMutationObserved(
                reviewBaseline(UnconfirmedKind.AddReviewNote, notes = listOf(open), body = "new", file = "file.txt"),
                listOf(open, note("n2", body = "new")),
            ),
        )
        assertFalse(
            reviewMutationObserved(
                reviewBaseline(UnconfirmedKind.ResolveReviewNote, notes = listOf(open), noteId = "n1"),
                listOf(open),
            ),
        )
        assertTrue(
            reviewMutationObserved(
                reviewBaseline(UnconfirmedKind.ResolveReviewNote, notes = listOf(open), noteId = "n1"),
                listOf(resolved),
            ),
        )
        assertFalse(
            reviewMutationObserved(
                reviewBaseline(UnconfirmedKind.ReopenReviewNote, notes = listOf(resolved), noteId = "n1"),
                listOf(resolved),
            ),
        )
        assertTrue(
            reviewMutationObserved(
                reviewBaseline(UnconfirmedKind.ReopenReviewNote, notes = listOf(resolved), noteId = "n1"),
                listOf(open),
            ),
        )
        assertFalse(
            reviewMutationObserved(
                reviewBaseline(UnconfirmedKind.RemoveReviewNote, notes = listOf(open), noteId = "n1"),
                listOf(open),
            ),
        )
        assertTrue(
            reviewMutationObserved(
                reviewBaseline(UnconfirmedKind.RemoveReviewNote, notes = listOf(open), noteId = "n1"),
                emptyList(),
            ),
        )
        assertFalse(
            reviewMutationObserved(
                reviewBaseline(UnconfirmedKind.RemoveReviewNote, notes = emptyList(), noteId = "n1"),
                emptyList(),
            ),
        )
    }

    @Test
    fun taskUnchangedReadsDoNotConfirm() {
        val queued = task("t1", TaskStatus.Queued)
        val summary = TaskSummary("t1", "Write tests", "queued")
        assertFalse(
            taskMutationObserved(
                taskBaseline(UnconfirmedKind.CompleteTask, "t1", revision = 5, status = TaskStatus.Queued, knownIds = setOf("t1")),
                TaskObservation(task = queued, revision = 5, listed = listOf(summary)),
            ),
        )
        assertFalse(
            taskMutationObserved(
                taskBaseline(UnconfirmedKind.CompleteTask, "t1", revision = 5, status = TaskStatus.Queued, knownIds = setOf("t1")),
                TaskObservation(task = queued, revision = 6, listed = listOf(summary)),
            ),
        )
        assertFalse(
            taskMutationObserved(
                taskBaseline(UnconfirmedKind.AddTask, null, revision = 5, status = null, title = "Write tests", knownIds = setOf("t1")),
                TaskObservation(listed = listOf(summary)),
            ),
        )
        assertFalse(
            taskMutationObserved(
                taskBaseline(UnconfirmedKind.DeleteTask, "t1", revision = 5, status = TaskStatus.Queued, knownIds = setOf("t1")),
                TaskObservation(task = queued, revision = 6, listed = emptyList()),
            ),
        )
        assertFalse(
            taskMutationObserved(
                taskBaseline(UnconfirmedKind.ClaimTask, "t1", revision = 5, status = TaskStatus.Queued, knownIds = setOf("t1")),
                TaskObservation(task = queued, revision = 6),
            ),
        )
        assertFalse(
            taskMutationObserved(
                taskBaseline(UnconfirmedKind.RetryTask, "t1", revision = 5, status = TaskStatus.Done, knownIds = setOf("t1")),
                TaskObservation(task = task("t1", TaskStatus.Done), revision = 5),
            ),
        )
    }

    @Test
    fun taskObservationConfirmsTheExpectedOutcome() {
        assertTrue(
            taskMutationObserved(
                taskBaseline(UnconfirmedKind.CompleteTask, "t1", revision = 5, status = TaskStatus.Queued, knownIds = setOf("t1")),
                TaskObservation(task = task("t1", TaskStatus.Done), revision = 6),
            ),
        )
        assertTrue(
            taskMutationObserved(
                taskBaseline(UnconfirmedKind.CompleteTask, "t1", revision = 5, status = TaskStatus.Queued, knownIds = setOf("t1")),
                TaskObservation(task = task("t1", TaskStatus.Running, gate = "make test"), revision = 6),
            ),
        )
        assertTrue(
            taskMutationObserved(
                taskBaseline(UnconfirmedKind.AddTask, null, null, null, title = "Write tests", knownIds = setOf("t1")),
                TaskObservation(listed = listOf(TaskSummary("t1", "Other", "queued"), TaskSummary("t2", "Write tests", "queued"))),
            ),
        )
        assertFalse(
            taskMutationObserved(
                taskBaseline(UnconfirmedKind.AddTask, null, null, null, title = "Write tests", knownIds = null),
                TaskObservation(listed = listOf(TaskSummary("t2", "Write tests", "queued"))),
            ),
        )
        assertTrue(
            taskMutationObserved(
                taskBaseline(UnconfirmedKind.DeleteTask, "t1", revision = 5, status = TaskStatus.Queued, knownIds = setOf("t1")),
                TaskObservation(notFound = true, listed = listOf(TaskSummary("t1", "Write tests", "queued"))),
            ),
        )
        assertTrue(
            taskMutationObserved(
                taskBaseline(UnconfirmedKind.DeleteTask, "t1", revision = 5, status = TaskStatus.Queued, knownIds = setOf("t1")),
                TaskObservation(listed = emptyList()),
            ),
        )
        assertFalse(
            taskMutationObserved(
                taskBaseline(UnconfirmedKind.DeleteTask, "t1", revision = 5, status = TaskStatus.Queued, knownIds = null),
                TaskObservation(listed = emptyList()),
            ),
        )
        assertTrue(
            taskMutationObserved(
                taskBaseline(UnconfirmedKind.ClaimTask, "t1", revision = 5, status = TaskStatus.Queued, knownIds = setOf("t1")),
                TaskObservation(task = task("t1", TaskStatus.Claimed), revision = 6),
            ),
        )
        assertTrue(
            taskMutationObserved(
                taskBaseline(UnconfirmedKind.RetryTask, "t1", revision = 5, status = TaskStatus.Done, knownIds = setOf("t1")),
                TaskObservation(task = task("t1", TaskStatus.Queued), revision = 6),
            ),
        )
        assertFalse(
            taskMutationObserved(
                taskBaseline(UnconfirmedKind.RetryTask, "t1", revision = 5, status = TaskStatus.Queued, knownIds = setOf("t1")),
                TaskObservation(task = task("t1", TaskStatus.Queued), revision = 6),
            ),
        )
    }

    @Test
    fun lostPromptStaysUnconfirmedUntilContentRevisionMoves() = runTest {
        val script = BoardScript(dropPrompt = true)
        val session = openBoardSession(this, agentMethods, script)
        val uhp = host(session, this)
        uhp.openAgent("7")
        advanceUntilIdle()
        assertEquals(11L, uhp.state.value.agentDetail.transcript?.contentRevision)
        assertTrue(uhp.promptAgent("ship it"))
        advanceUntilIdle()
        assertEquals(UnconfirmedKind.AgentPrompt, uhp.state.value.agentDetail.unconfirmed)
        assertFalse(uhp.promptAgent("again"))
        script.transcript = "before-reread"
        uhp.checkAgent()
        advanceUntilIdle()
        assertEquals("before-reread", uhp.state.value.agentDetail.transcript?.text)
        assertEquals(11L, uhp.state.value.agentDetail.transcript?.contentRevision)
        assertEquals(UnconfirmedKind.AgentPrompt, uhp.state.value.agentDetail.unconfirmed)
        script.contentRevision = 14
        script.transcript = "before\nship it"
        uhp.checkAgent()
        advanceUntilIdle()
        assertNull(uhp.state.value.agentDetail.unconfirmed)
        assertEquals(1, script.calls.count { it == Methods.AGENT_PROMPT })
        uhp.close()
        session.close()
    }

    @Test
    fun promptTimeoutStaysUnconfirmedUntilReadPassesHostBaseline() = runTest {
        val script = BoardScript(promptEvidence = "timeout")
        val session = openBoardSession(this, agentMethods, script)
        val uhp = host(session, this)
        uhp.openAgent("7")
        advanceUntilIdle()
        assertTrue(uhp.promptAgent("ship it"))
        advanceUntilIdle()
        assertEquals(UnconfirmedKind.AgentPrompt, uhp.state.value.agentDetail.unconfirmed)
        assertEquals(11L, uhp.state.value.agentDetail.transcript?.contentRevision)
        uhp.checkAgent()
        advanceUntilIdle()
        assertEquals(UnconfirmedKind.AgentPrompt, uhp.state.value.agentDetail.unconfirmed)
        script.contentRevision = 12
        uhp.checkAgent()
        advanceUntilIdle()
        assertNull(uhp.state.value.agentDetail.unconfirmed)
        assertEquals(1, script.calls.count { it == Methods.AGENT_PROMPT })
        uhp.close()
        session.close()
    }

    @Test
    fun acceptedPromptDoesNotStayUnconfirmed() = runTest {
        val script = BoardScript(promptEvidence = "queued")
        val session = openBoardSession(this, agentMethods, script)
        val uhp = host(session, this)
        uhp.openAgent("7")
        advanceUntilIdle()
        assertTrue(uhp.promptAgent("ship it"))
        advanceUntilIdle()
        assertNull(uhp.state.value.agentDetail.unconfirmed)
        assertFalse(uhp.state.value.agentDetail.sending)
        uhp.close()
        session.close()
    }

    @Test
    fun lostKeysStayUnconfirmedUntilContentRevisionMoves() = runTest {
        val script = BoardScript(dropKeys = true)
        val session = openBoardSession(this, agentMethods, script)
        val uhp = host(session, this)
        uhp.openAgent("7")
        advanceUntilIdle()
        uhp.sendAgentKeys(listOf(AgentKey.ENTER))
        advanceUntilIdle()
        assertEquals(UnconfirmedKind.AgentKeys, uhp.state.value.agentDetail.unconfirmed)
        uhp.sendAgentKeys(listOf(AgentKey.ENTER))
        uhp.checkAgent()
        advanceUntilIdle()
        assertEquals(UnconfirmedKind.AgentKeys, uhp.state.value.agentDetail.unconfirmed)
        script.contentRevision = 12
        uhp.checkAgent()
        advanceUntilIdle()
        assertNull(uhp.state.value.agentDetail.unconfirmed)
        assertEquals(1, script.calls.count { it == Methods.AGENT_KEYS })
        uhp.close()
        session.close()
    }

    @Test
    fun lostNoteSendStaysUnconfirmedUntilDeliveryAppears() = runTest {
        val script = BoardScript(dropSend = true)
        val session = openBoardSession(this, reviewMethods, script)
        val uhp = host(session, this)
        uhp.show(HostSection.Review)
        advanceUntilIdle()
        assertEquals(1, uhp.state.value.review.notes.size)
        uhp.sendReviewNotes("7")
        advanceUntilIdle()
        assertEquals(UnconfirmedKind.SendNotes, uhp.state.value.review.unconfirmed)
        uhp.sendReviewNotes("7")
        uhp.checkNotes()
        advanceUntilIdle()
        assertEquals(UnconfirmedKind.SendNotes, uhp.state.value.review.unconfirmed)
        assertTrue(uhp.state.value.review.notes.single().deliveries.isEmpty())
        script.noteDelivered = true
        uhp.checkNotes()
        advanceUntilIdle()
        assertNull(uhp.state.value.review.unconfirmed)
        assertEquals("7", uhp.state.value.review.notes.single().deliveries.single().target)
        assertEquals(1, script.calls.count { it == Methods.DIFF_NOTE_SEND })
        uhp.close()
        session.close()
    }

    @Test
    fun lostTaskAddStaysUnconfirmedUntilTheTitleAppears() = runTest {
        val script = BoardScript(dropAdd = true, tasks = mutableListOf(scriptTask("t1", "Other")))
        val session = openBoardSession(this, addTaskMethods, script)
        val uhp = host(session, this)
        uhp.show(HostSection.Tasks)
        advanceUntilIdle()
        uhp.addTask("Write tests", emptyList())
        advanceUntilIdle()
        assertEquals(UnconfirmedKind.AddTask, uhp.state.value.tasks.unconfirmed)
        uhp.addTask("Write tests", emptyList())
        uhp.checkTasks()
        advanceUntilIdle()
        assertEquals(UnconfirmedKind.AddTask, uhp.state.value.tasks.unconfirmed)
        assertEquals(listOf("t1"), uhp.state.value.tasks.tasks.map { it.id })
        script.tasks += scriptTask("t2", "Write tests")
        uhp.checkTasks()
        advanceUntilIdle()
        assertNull(uhp.state.value.tasks.unconfirmed)
        assertEquals(1, script.calls.count { it == Methods.TASK_ADD })
        uhp.close()
        session.close()
    }

    @Test
    fun failedTaskReadDoesNotLockAndCompleteWaitsForRevision() = runTest {
        val script = BoardScript(dropGetsRemaining = 1, dropDone = true)
        val session = openBoardSession(this, taskMethods, script)
        val uhp = host(session, this)
        uhp.show(HostSection.Tasks)
        advanceUntilIdle()
        uhp.completeTask("t1")
        advanceUntilIdle()
        assertNull(uhp.state.value.tasks.unconfirmed)
        assertNotNull(uhp.state.value.tasks.errorText)
        assertEquals(0, script.calls.count { it == Methods.TASK_DONE })
        uhp.completeTask("t1")
        advanceUntilIdle()
        assertEquals(UnconfirmedKind.CompleteTask, uhp.state.value.tasks.unconfirmed)
        assertEquals("t1", uhp.state.value.tasks.unconfirmedTaskId)
        val done = script.requests.single { it.method == Methods.TASK_DONE }
        assertEquals("5", done.params.getValue("if_revision").jsonPrimitive.content)
        uhp.checkTasks()
        advanceUntilIdle()
        assertEquals(UnconfirmedKind.CompleteTask, uhp.state.value.tasks.unconfirmed)
        assertEquals("queued", uhp.state.value.tasks.tasks.single().status)
        script.taskStatus = "done"
        script.taskRevision = 6
        uhp.checkTasks()
        advanceUntilIdle()
        assertNull(uhp.state.value.tasks.unconfirmed)
        assertNull(uhp.state.value.tasks.unconfirmedTaskId)
        assertEquals(1, script.calls.count { it == Methods.TASK_DONE })
        uhp.close()
        session.close()
    }
}

private val agentMethods =
    listOf(Methods.AGENT_GET, Methods.AGENT_READ, Methods.AGENT_PROMPT, Methods.AGENT_KEYS)

private val reviewMethods =
    listOf(Methods.DIFF_LIST, Methods.DIFF_NOTE_LIST, Methods.DIFF_NOTE_SEND)

private val addTaskMethods = listOf(Methods.TASK_LIST, Methods.TASK_ADD)

private val taskMethods = listOf(Methods.TASK_LIST, Methods.TASK_GET, Methods.TASK_DONE)

private data class ScriptTask(val id: String, val title: String, val status: String)

private fun scriptTask(id: String, title: String, status: String = "queued") = ScriptTask(id, title, status)

private class BoardScript(
    var contentRevision: Long = 11,
    var transcript: String = "before",
    var dropPrompt: Boolean = false,
    var dropKeys: Boolean = false,
    var promptEvidence: String? = null,
    var dropSend: Boolean = false,
    var noteDelivered: Boolean = false,
    var dropAdd: Boolean = false,
    var dropDone: Boolean = false,
    var dropGetsRemaining: Int = 0,
    var taskStatus: String = "queued",
    var taskRevision: Long = 5,
    var tasks: MutableList<ScriptTask> = mutableListOf(scriptTask("t1", "Write tests")),
) {
    val calls: MutableList<String> = mutableListOf()
    val requests: MutableList<UhpRequest> = mutableListOf()

    fun record(request: UhpRequest) {
        calls += request.method
        requests += request
    }

    fun drop(method: String): Boolean =
        when (method) {
            Methods.AGENT_PROMPT -> dropPrompt
            Methods.AGENT_KEYS -> dropKeys
            Methods.DIFF_NOTE_SEND -> dropSend
            Methods.TASK_ADD -> dropAdd
            Methods.TASK_DONE -> dropDone
            Methods.TASK_GET -> {
                if (dropGetsRemaining <= 0) {
                    false
                } else {
                    dropGetsRemaining -= 1
                    true
                }
            }
            else -> false
        }
}

private fun host(session: LuviaSession, scope: CoroutineScope): HostUhp {
    val runtime = sampleRuntime()
    return HostUhp(session = { session }, runtime = { runtime }, scope = scope).also {
        it.applyRuntime(runtime)
    }
}

private suspend fun openBoardSession(
    scope: CoroutineScope,
    methods: List<String>,
    script: BoardScript,
): LuviaSession {
    val factory =
        ScriptedFactory(scope) { framer ->
            val prelude = parseObject(framer.readFrame())
            when (prelude["operation"]?.let { (it as JsonPrimitive).content }) {
                "discover" ->
                    framer.writeFrame(
                        """{"version":1,"sessions":[{"name":"default","default":true,"running":true,"transport":"unix_socket"}]}""",
                    )
                "open" -> {
                    framer.writeFrame("""{"version":1,"status":"ready","session":"default"}""")
                    try {
                        while (true) {
                            val request = decodeUhpRequest(framer.readFrame())
                            script.record(request)
                            if (script.drop(request.method)) return@ScriptedFactory
                            writeResult(framer, request.id, payload(request, methods, script))
                        }
                    } catch (_: FrameException) {
                    }
                }
            }
        }
    return (LuviaClient(factory).open("default") as Outcome.Ok).value
}

private fun payload(request: UhpRequest, methods: List<String>, script: BoardScript): JsonObject =
    when (request.method) {
        Methods.CAPABILITIES -> capabilities(methods)
        Methods.AGENT_GET ->
            buildJsonObject {
                put("type", "agent_get")
                put("pane", "7")
                put("status", "blocked")
            }
        Methods.AGENT_READ ->
            buildJsonObject {
                put("type", "agent_read")
                put("pane", "7")
                put("text", script.transcript)
                put("content_revision", script.contentRevision)
                put("terminal_id", "term-1")
            }
        Methods.AGENT_PROMPT ->
            buildJsonObject {
                put("type", "agent_prompt")
                put("pane", "7")
                put("submitted", true)
                put("matched", false)
                put("status", "working")
                put("baseline_revision", 11)
                put("content_revision", 14)
                put("evidence", script.promptEvidence ?: "queued")
            }
        Methods.DIFF_LIST ->
            buildJsonObject {
                put("type", "diff_list")
                put("refreshing", false)
                put("files", buildJsonArray { })
            }
        Methods.DIFF_NOTE_LIST -> noteList(script.noteDelivered)
        Methods.TASK_LIST -> taskList(script)
        Methods.TASK_GET -> taskGet(script)
        else -> buildJsonObject { put("type", "ok") }
    }

private fun capabilities(methods: List<String>): JsonObject =
    buildJsonObject {
        put("type", "uhp_capabilities")
        put(
            "protocol",
            buildJsonObject {
                put("name", "luvus-uhp")
                put("major", 1)
                put("minor", 0)
            },
        )
        put("methods", buildJsonArray { methods.forEach { add(JsonPrimitive(it)) } })
        put("event_sequence", 10)
    }

private fun noteList(delivered: Boolean): JsonObject =
    buildJsonObject {
        put("type", "diff_notes")
        put(
            "notes",
            buildJsonArray {
                add(
                    buildJsonObject {
                        put("id", "n1")
                        put("body", "check this")
                        put("state", "open")
                        put("path", "file.txt")
                        put(
                            "deliveries",
                            buildJsonArray {
                                if (delivered) {
                                    add(
                                        buildJsonObject {
                                            put("target", "7")
                                            put("delivered_at_ms", 10)
                                        },
                                    )
                                }
                            },
                        )
                    },
                )
            },
        )
    }

private fun taskList(script: BoardScript): JsonObject =
    buildJsonObject {
        put("type", "task_list")
        put(
            "tasks",
            buildJsonArray {
                script.tasks.forEach { row ->
                    add(
                        buildJsonObject {
                            put("id", row.id)
                            put("title", row.title)
                            put("status", if (row.id == "t1") script.taskStatus else row.status)
                            put("created", 1)
                            put("updated", 1)
                        },
                    )
                }
            },
        )
    }

private fun taskGet(script: BoardScript): JsonObject =
    buildJsonObject {
        put("type", "task")
        put("revision", script.taskRevision)
        put(
            "task",
            buildJsonObject {
                put("id", "t1")
                put("title", "Write tests")
                put("status", script.taskStatus)
                put("created", 1)
                put("updated", 1)
            },
        )
    }

private suspend fun writeResult(framer: NdjsonFramer, id: String, result: JsonObject) {
    framer.writeFrame(
        compactJson.encodeToString(
            JsonObject.serializer(),
            buildJsonObject {
                put("id", id)
                put("result", result)
            },
        ),
    )
}

private fun note(
    id: String,
    body: String = "check this",
    state: ReviewNoteState? = ReviewNoteState.OPEN,
    deliveries: List<ReviewNoteDelivery> = emptyList(),
): ReviewNote =
    ReviewNote(
        id = id,
        review = null,
        author = "external",
        kind = ReviewNoteKind.ISSUE,
        body = body,
        state = state,
        path = "file.txt",
        layer = DiffLayer.WORKTREE,
        side = "new",
        startLine = 1,
        endLine = 1,
        revision = 1,
        deliveries = deliveries,
        createdAtMs = 1,
        updatedAtMs = 1,
    )

private fun reviewBaseline(
    kind: UnconfirmedKind,
    notes: List<ReviewNote>,
    noteId: String? = null,
    body: String? = null,
    file: String? = null,
    sendTo: String? = null,
): ReviewBaseline = ReviewBaseline(kind, notes, noteId, body, file, sendTo)

private fun task(
    id: String,
    status: TaskStatus,
    gate: String? = null,
): Task =
    Task(
        id = id,
        title = "Write tests",
        status = status,
        assignee = null,
        deps = emptyList(),
        paths = emptyList(),
        gate = gate,
        outputs = emptyList(),
        notes = emptyList(),
        worktree = null,
        branch = null,
        context = null,
        created = 1,
        updated = 1,
    )

private fun taskBaseline(
    kind: UnconfirmedKind,
    taskId: String?,
    revision: Long?,
    status: TaskStatus?,
    title: String? = null,
    knownIds: Set<String>? = null,
): TaskBaseline = TaskBaseline(kind, taskId, revision, status, title, knownIds)

private fun sampleRuntime(): HostRuntime {
    val agent = AgentSummary(paneId = "7", name = "opus", status = AgentStatus.Blocked)
    return HostRuntime(
        profile =
            HostProfile(
                id = "host-1",
                hostId = "ab".repeat(16),
                name = "studio",
                user = "misaka",
                hostKeys = setOf("SHA256:abc"),
                bridgePath = "/usr/local/bin/luvia-host",
                role = HostRole.Controller,
                lastStatus = HostStatus.Unknown,
                lastUpdatedEpochMs = 0L,
                topology = null,
                hints = listOf("studio.tailnet"),
                port = 22,
            ),
        link = HostLink.Idle,
        snapshot =
            SessionSnapshot(
                sessionName = "default",
                serverGeneration = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                eventSequence = 1,
                workspaces = emptyList(),
                panes = emptyList(),
                agents = listOf(agent),
            ),
        tasks = emptyList(),
        freshness = ConnectionFreshness.Offline,
    )
}
