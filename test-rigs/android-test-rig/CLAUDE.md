# android-test-rig

Multi-module Android project for testing Omnivore dashboard ingestion of JaCoCo XML coverage reports (unit and instrumented tests). Uses Clean Architecture + MVI.

## How to Run

### Unit test coverage (AGP JaCoCo + Gradle JaCoCo)

```sh
# Generate JaCoCo XML for the Android :app module
./gradlew :app:createDebugUnitTestCoverageReport
# → app/build/reports/coverage/test/debug/report.xml

# Generate JaCoCo XML for the JVM library modules
./gradlew :domain:jacocoTestReport :data:jacocoTestReport :common:jacocoTestReport
# → <module>/build/reports/jacoco/test/jacocoTestReport.xml

# Upload to dashboard (recorded as target=JVM_UNIT, source=jacoco)
curl -X POST "http://localhost:3000/api/v1/ingest/coverage?format=jacoco&project_id=android-test-rig&project_name=Android+Test+Rig" \
  --data-binary @app/build/reports/coverage/test/debug/report.xml
```

### Instrumented test coverage (requires connected emulator/device)

```sh
./gradlew :app:createDebugAndroidTestCoverageReport
# → app/build/reports/coverage/androidTest/debug/connected/report.xml

# Upload with target=ANDROID_INSTRUMENTED so it tracks as a separate series
curl -X POST "http://localhost:3000/api/v1/ingest/coverage?format=jacoco&target=ANDROID_INSTRUMENTED&project_id=android-test-rig&project_name=Android+Test+Rig" \
  --data-binary @app/build/reports/coverage/androidTest/debug/connected/report.xml
```

## Modules

```
:domain    Pure Kotlin — model, repository interface, use cases (Gradle JaCoCo)
:data      Pure Kotlin — InMemoryTaskRepository (depends on :domain, Gradle JaCoCo)
:common    Pure Kotlin — validation + formatting utilities (depends on :domain, Gradle JaCoCo)
:app       Android — presentation layer only (depends on :domain, :data, :common; AGP JaCoCo)
```

Dependency graph: `common → domain`, `data → domain`, `app → domain/data/common`

## Architecture (Clean Architecture + MVI)

```
domain/
  model/         Task data class with Priority enum
  repository/    TaskRepository interface
  usecase/       GetTasks, AddTask, ToggleTask, DeleteTask use cases

data/
  repository/    InMemoryTaskRepository implementation

common/
  validation/    TaskValidator — title/description validation, sanitization
  formatting/    TaskFormatter — task line, list, summary, priority breakdown

app/
  presentation/
    TaskListContract.kt   MVI State, Intent, Effect definitions
    TaskListViewModel.kt  ViewModel processing intents → state + effects
```

## Source Files & Intentional Gaps

| Module | File | Untested |
|---|---|---|
| domain | `Task.kt` | `isOverdue()`, description search |
| domain | `GetTasksUseCase.kt` | `COMPLETED` filter |
| domain | `AddTaskUseCase.kt` | Title > 200 chars validation |
| domain | `ToggleTaskUseCase.kt` | Fully untested |
| domain | `DeleteTaskUseCase.kt` | Fully untested |
| data | `InMemoryTaskRepository.kt` | `updateTask()`, `getTasksByPriority()` |
| common | `TaskValidator.kt` | `validateDescription()`, `validateTask()`, `sanitizeDescription()`, title > 200 |
| common | `TaskFormatter.kt` | `formatPriorityBreakdown()`, `formatSummary()` empty, multi-task list |
| app | `TaskListViewModel.kt` | Toggle, delete, add, setFilter, effects |
| app | `TaskListContract.kt` | `activeCount`, `completedCount` |
