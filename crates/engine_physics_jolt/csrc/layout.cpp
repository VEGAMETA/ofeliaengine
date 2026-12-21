// Sizes and field offsets of the JoltC structs the Rust bindings mirror, so tests can
// check that both sides agree (engine_physics_jolt/src/ffi.rs).
#include <Jolt/Jolt.h>
#include <Jolt/Core/JobSystem.h>
#include "joltc.h"
#include <cstddef>

// Count submissions as well as executions. Jolt can skip an already executed job,
// masking a duplicate enqueue if we only check the result of a physics step.
extern "C" bool engine_joltc_check_batches()
{
    int queued = 0, ran = 0;
    JPH_JobSystemConfig cfg{};
    cfg.context = &queued;
    cfg.maxConcurrency = 1;
    cfg.queueJob = [](void* ctx, JPH_JobFunction* job, void* arg) {
        ++*static_cast<int*>(ctx);
        job(arg);
    };
    cfg.queueJobs = [](void* ctx, JPH_JobFunction* job, void** args, uint32_t count) {
        for (uint32_t i = 0; i < count; ++i) {
            ++*static_cast<int*>(ctx);
            job(args[i]);
        }
    };
    auto* raw = JPH_JobSystemCallback_Create(&cfg);
    auto* jobs = reinterpret_cast<JPH::JobSystem*>(raw);
    bool ok;
    {
        JPH::JobSystem::JobHandle handles[4];
        auto work = [&ran]() { ++ran; };
        jobs->CreateJobs("ready", JPH::Color::sWhite, work, handles, 4);
        ok = queued == 4 && ran == 4;
        jobs->CreateJobs("blocked", JPH::Color::sWhite, work, handles, 4, 1);
        ok = ok && queued == 4 && ran == 4;
        for (const auto& handle : handles)
            handle.RemoveDependency();
        ok = ok && queued == 8 && ran == 8;
    }
    JPH_JobSystem_Destroy(raw);
    return ok;
}

#define SIZE(T) extern "C" size_t engine_joltc_sizeof_##T(void) { return sizeof(T); }
#define OFFSET(T, F) extern "C" size_t engine_joltc_offsetof_##T##_##F(void) { return offsetof(T, F); }

SIZE(JPH_Vec3)
SIZE(JPH_Quat)
SIZE(JPH_RMat4)
SIZE(JPH_RayCastResult)
SIZE(JPH_PhysicsSystemSettings)
OFFSET(JPH_PhysicsSystemSettings, broadPhaseLayerInterface)
SIZE(JPH_PhysicsStepListenerContext)
SIZE(JPH_SubShapeIDPair)
SIZE(JPH_IndexedTriangle)
SIZE(JPH_CollideShapeSettings)
SIZE(JPH_CollideShapeResult)
OFFSET(JPH_CollideShapeResult, bodyID2)
SIZE(JPH_ConstraintSettings)
SIZE(JPH_FixedConstraintSettings)
OFFSET(JPH_FixedConstraintSettings, point1)
OFFSET(JPH_FixedConstraintSettings, axisY2)
SIZE(JPH_PointConstraintSettings)
OFFSET(JPH_PointConstraintSettings, point2)
SIZE(JPH_HingeConstraintSettings)
OFFSET(JPH_HingeConstraintSettings, limitsMin)
OFFSET(JPH_HingeConstraintSettings, motorSettings)
SIZE(JPH_DistanceConstraintSettings)
OFFSET(JPH_DistanceConstraintSettings, minDistance)
SIZE(JPH_SliderConstraintSettings)
OFFSET(JPH_SliderConstraintSettings, limitsMin)
OFFSET(JPH_SliderConstraintSettings, motorSettings)
SIZE(JPH_BodyLockRead)
SIZE(JobSystemThreadPoolConfig)
SIZE(JPH_JobSystemConfig)
OFFSET(JPH_JobSystemConfig, maxConcurrency)
SIZE(JPH_MassProperties)
