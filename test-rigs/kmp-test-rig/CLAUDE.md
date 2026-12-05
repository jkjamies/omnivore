# kmp-test-rig

Multi-module Kotlin/JVM sample project for testing Omnivore dashboard ingestion of [Kover](https://github.com/Kotlin/kotlinx-kover) XML coverage reports. Uses Clean Architecture + MVI and contains intentionally partial test coverage to exercise reporting.

## How to Run

```sh
# Run tests and generate an aggregated JaCoCo-compatible Kover XML report
./gradlew koverXmlReport
# → build/reports/kover/report.xml

# Upload report to dashboard (requires running dashboard)
curl -X POST "http://localhost:3000/api/v1/ingest/coverage?format=kover&project_id=kmp-test-rig&project_name=KMP+Test+Rig" \
  --data-binary @build/reports/kover/report.xml
```

Kover is applied to the root project and all subprojects (`:core`, `:app`) and aggregated via `kover(project(...))` dependencies into a single `build/reports/kover/report.xml`.

## Architecture (Clean Architecture + MVI)

```
core/ (domain layer)
  model/         User, OpResult sealed class
  repository/    UserRepository interface
  usecase/       AddUser, GetUsers, DeactivateUser, RemoveUser use cases
  Validation.kt  Shared validation utilities

app/ (data + presentation + utilities)
  data/repository/   InMemoryUserRepository implementation
  presentation/      MVI: UserListContract (State/Intent/Effect) + UserListStore
  util/              Calculator, StringUtils (coverage targets with intentional gaps)
```

## Intentional Coverage Gaps

| Layer | File | Untested |
|---|---|---|
| Domain | `OpResult.kt` | `map()` |
| Domain | `Validation.kt` | `isValidName()` edge cases, email dot-after-@ |
| Domain | `GetUsersUseCase.kt` | `INACTIVE` filter |
| Domain | `DeactivateUserUseCase.kt` | Fully untested (only exercised via store) |
| Domain | `RemoveUserUseCase.kt` | Fully untested (only exercised via store) |
| Data | `InMemoryUserRepository.kt` | `update()`, `findByEmail()`, `getAll()` |
| Presentation | `UserListStore.kt` | Deactivate, remove, setFilter, error effects |
| Presentation | `UserListContract.kt` | `activeCount`, `inactiveCount` |
| Util | `Calculator.kt` | `multiply()`, medium/large branches |
| Util | `StringUtils.kt` | `toCamelCase()`, `countWords()`, truncate edge cases |
