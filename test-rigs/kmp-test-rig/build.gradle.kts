plugins {
    kotlin("jvm") version "2.4.21" apply false
    // Kover produces a JaCoCo-compatible XML report (`koverXmlReport`) that the
    // Omnivore dashboard ingests via `?format=kover`.
    id("org.jetbrains.kotlinx.kover") version "0.9.11"
}

subprojects {
    apply(plugin = "org.jetbrains.kotlin.jvm")
    apply(plugin = "org.jetbrains.kotlinx.kover")

    configure<org.jetbrains.kotlin.gradle.dsl.KotlinJvmProjectExtension> {
        jvmToolchain(17)
    }

    dependencies {
        "testImplementation"("io.kotest:kotest-runner-junit5:6.2.5")
        "testImplementation"("io.kotest:kotest-assertions-core:6.2.5")
    }

    tasks.withType<Test> {
        useJUnitPlatform()
    }
}

// Aggregate every subproject's coverage into the root `koverXmlReport`
// (build/reports/kover/report.xml).
dependencies {
    kover(project(":core"))
    kover(project(":app"))
}
