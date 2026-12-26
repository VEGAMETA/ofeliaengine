// Semantic symbol resolution and cross-file reference collection for Luau 0.736
// (ADR 0128). Runs strictly within one active `Luau::Frontend` snapshot: `AstLocal*`
// pointers are never stored across Frontend mutations and never cross FFI.

#include "analysis.hpp"

#include "Luau/Ast.h"
#include "Luau/AstQuery.h"
#include "Luau/Module.h"
#include "Luau/Scope.h"
#include "Luau/Type.h"
#include "Luau/TypePack.h"

#include <algorithm>
#include <cstdint>
#include <cstring>
#include <set>
#include <string>
#include <unordered_set>
#include <vector>

namespace
{

// Mirror Rust `SymbolKind` discriminants.
constexpr uint32_t SYM_LOCAL = 0;
constexpr uint32_t SYM_GLOBAL = 1;
constexpr uint32_t SYM_PROPERTY = 2;
constexpr uint32_t SYM_TYPE = 3;
constexpr uint32_t SYM_COMPONENT = 4;
constexpr uint32_t SYM_BUILTIN = 5;

// Mirror Rust `ReferenceKind` discriminants.
constexpr uint32_t REF_DEFINITION = 0;
constexpr uint32_t REF_WRITE = 1;
constexpr uint32_t REF_READ = 2;
constexpr uint32_t REF_TYPE = 3;
constexpr uint32_t REF_POTENTIAL_DYNAMIC = 4;

// Bitflags for `EngineSymbolQueryInfo::flags`.
constexpr uint32_t FLAG_EXPORTED = 1u << 0;
constexpr uint32_t FLAG_AMBIGUOUS = 1u << 1;
constexpr uint32_t FLAG_NEEDS_ALL_MODULES = 1u << 2;
constexpr uint32_t FLAG_SERIALIZED_COMPONENT_PROP = 1u << 3;
constexpr uint32_t FLAG_ENGINE_HOOK = 1u << 4;
constexpr uint32_t FLAG_BUILTIN_ORIGIN = 1u << 5;
constexpr uint32_t FLAG_IMPLICIT_SELF = 1u << 6;

// Binding kinds for `engine_analysis_snapshot_bindings` (virtual-snapshot verification).
constexpr uint32_t BIND_LOCAL_DECL = 0;
constexpr uint32_t BIND_LOCAL_USE = 1;
constexpr uint32_t BIND_GLOBAL_USE = 2;
constexpr uint32_t BIND_INDEX_NAME = 3;
constexpr uint32_t BIND_RECORD_KEY = 4;
constexpr uint32_t BIND_TYPE_ALIAS_DECL = 5;
constexpr uint32_t BIND_TYPE_REF_NAME = 6;
constexpr uint32_t BIND_TYPE_REF_PREFIX = 7;
constexpr uint32_t BIND_TYPE_TABLE_PROP = 8;

bool isComponentLifecycleHook(const std::string& name)
{
    return name == "on_start" || name == "on_tick" || name == "on_frame" || name == "on_stop" ||
           name == "on_touch" || name == "on_untouch" || name == "on_load" ||
           name == "on_animation_event" || name == "on_reload";
}

bool isComponentReservedField(const std::string& name)
{
    return isComponentLifecycleHook(name) || name == "name" || name == "props";
}

bool isSystemLifecycleHook(const std::string& name)
{
    return name == "on_tick" || name == "on_frame";
}

bool isBuiltinPrimitiveTypeName(const std::string& name)
{
    return name == "nil" || name == "boolean" || name == "number" || name == "string" ||
           name == "thread" || name == "buffer" || name == "vector" || name == "any" ||
           name == "unknown" || name == "never";
}

bool isValidLoc(const Luau::Location& l)
{
    return !(l.begin.line == 0 && l.begin.column == 0 && l.end.line == 0 && l.end.column == 0);
}

bool locContains(const Luau::Location& l, const Luau::Position& p, bool closed)
{
    if (!isValidLoc(l))
        return false;
    return closed ? (l.begin <= p && p <= l.end) : (l.begin <= p && p < l.end);
}

uint64_t locSpan(const Luau::Location& l)
{
    uint64_t dl = l.end.line >= l.begin.line ? (l.end.line - l.begin.line) : 0;
    uint64_t dc = (dl == 0 && l.end.column >= l.begin.column) ? (l.end.column - l.begin.column) : 0;
    return (dl << 32) | dc;
}

bool isBuiltinModule(const std::string& mod)
{
    return !mod.empty() && mod[0] == '@';
}

// Inner content location of a single-line string literal (`"foo"` -> `foo`).
Luau::Location stringInnerLoc(const Luau::Location& l)
{
    if (l.begin.line == l.end.line && l.end.column >= l.begin.column + 2)
        return Luau::Location{Luau::Position{l.begin.line, l.begin.column + 1}, Luau::Position{l.end.line, l.end.column - 1}};
    return l;
}

struct PropertyOrigin
{
    std::string module;
    Luau::Location tableLoc;
    Luau::Location propLoc;
    std::string externName;
    std::string fnModule;
    Luau::Location fnOrigLoc;

    bool hasTable() const
    {
        return !module.empty() && !isBuiltinModule(module) && isValidLoc(tableLoc);
    }

    bool hasProp() const
    {
        return !module.empty() && !isBuiltinModule(module) && isValidLoc(propLoc);
    }

    bool hasFn() const
    {
        return !fnModule.empty() && !isBuiltinModule(fnModule) && isValidLoc(fnOrigLoc);
    }

    bool hasExtern() const
    {
        return !externName.empty();
    }

    bool isEmpty() const
    {
        return !hasTable() && !hasProp() && !hasFn() && !hasExtern();
    }

    bool matches(const PropertyOrigin& o) const
    {
        if (hasExtern() && o.hasExtern() && externName == o.externName)
            return true;
        if (hasTable() && o.hasTable() && module == o.module && tableLoc == o.tableLoc)
            return true;
        if (hasProp() && o.hasProp() && module == o.module && propLoc == o.propLoc)
            return true;
        if (hasFn() && o.hasFn() && fnModule == o.fnModule && fnOrigLoc == o.fnOrigLoc)
            return true;
        return false;
    }

    bool sameIdentity(const PropertyOrigin& o) const
    {
        return module == o.module && tableLoc == o.tableLoc && propLoc == o.propLoc && externName == o.externName &&
               fnModule == o.fnModule && fnOrigLoc == o.fnOrigLoc;
    }
};

void pushUniqueOrigin(std::vector<PropertyOrigin>& out, const PropertyOrigin& origin)
{
    if (origin.isEmpty())
        return;
    for (const auto& existing : out)
    {
        if (existing.sameIdentity(origin))
            return;
    }
    out.push_back(origin);
}

// Extracts canonical property origins for `propName` from a Luau `TypeId`, unwrapping
// `follow`, `MetatableType` (+ `__index`), `UnionType`, `IntersectionType`, `TableType`,
// and `ExternType`. Sets `sawMultipleUnrelated` when a union mixes distinct owners, and
// sets `sawBuiltin` when the property originates in `@luau` / `@ofelia` definitions.
void collectOriginsFromType(
    Luau::TypeId ty,
    const std::string& propName,
    const std::string& fallbackModule,
    std::vector<PropertyOrigin>& out,
    bool& sawMultipleUnrelated,
    std::unordered_set<const void*>& visited,
    int depth = 0,
    bool* sawBuiltin = nullptr
)
{
    if (!ty || depth > 16)
        return;
    ty = Luau::follow(ty);
    if (!visited.insert(static_cast<const void*>(ty)).second)
        return;

    if (const auto* tbl = Luau::get<Luau::TableType>(ty))
    {
        auto it = tbl->props.find(propName);
        if (it != tbl->props.end())
        {
            if (sawBuiltin)
            {
                bool builtinMod = isBuiltinModule(tbl->definitionModuleName);
                bool builtinImplicit = tbl->definitionModuleName.empty() && !isValidLoc(tbl->definitionLocation) &&
                                       (!it->second.location || !isValidLoc(*it->second.location));
                if (builtinMod || builtinImplicit)
                    *sawBuiltin = true;
            }
            PropertyOrigin o;
            o.module = tbl->definitionModuleName.empty() ? fallbackModule : tbl->definitionModuleName;
            o.tableLoc = tbl->definitionLocation;
            if (it->second.location)
                o.propLoc = *it->second.location;
            if (auto readTy = it->second.readTy)
            {
                if (const auto* fn = Luau::get<Luau::FunctionType>(Luau::follow(*readTy)))
                {
                    if (fn->definition && fn->definition->definitionModuleName && isValidLoc(fn->definition->originalNameLocation))
                    {
                        o.fnModule = *fn->definition->definitionModuleName;
                        o.fnOrigLoc = fn->definition->originalNameLocation;
                    }
                }
            }
            pushUniqueOrigin(out, o);
        }
        return;
    }

    if (const auto* mt = Luau::get<Luau::MetatableType>(ty))
    {
        collectOriginsFromType(mt->table, propName, fallbackModule, out, sawMultipleUnrelated, visited, depth + 1, sawBuiltin);
        Luau::TypeId meta = Luau::follow(mt->metatable);
        if (const auto* metaTbl = Luau::get<Luau::TableType>(meta))
        {
            auto idx = metaTbl->props.find("__index");
            if (idx != metaTbl->props.end() && idx->second.readTy)
            {
                collectOriginsFromType(
                    *idx->second.readTy, propName, fallbackModule, out, sawMultipleUnrelated, visited, depth + 1, sawBuiltin
                );
            }
        }
        return;
    }

    if (const auto* ext = Luau::get<Luau::ExternType>(ty))
    {
        // Walk ExternType inheritance chain to find the declaring class.
        const Luau::ExternType* cur = ext;
        int hops = 0;
        while (cur && hops < 16)
        {
            auto it = cur->props.find(propName);
            if (it != cur->props.end())
            {
                if (sawBuiltin && (cur->definitionModuleName.empty() || isBuiltinModule(cur->definitionModuleName)))
                    *sawBuiltin = true;
                PropertyOrigin o;
                o.externName = cur->name;
                o.module = cur->definitionModuleName;
                if (it->second.location)
                    o.propLoc = *it->second.location;
                pushUniqueOrigin(out, o);
                return;
            }
            if (!cur->parent)
                break;
            cur = Luau::get<Luau::ExternType>(Luau::follow(*cur->parent));
            hops++;
        }
        return;
    }

    if (const auto* inter = Luau::get<Luau::IntersectionType>(ty))
    {
        for (Luau::TypeId part : inter->parts)
            collectOriginsFromType(part, propName, fallbackModule, out, sawMultipleUnrelated, visited, depth + 1, sawBuiltin);
        return;
    }

    if (const auto* uni = Luau::get<Luau::UnionType>(ty))
    {
        size_t distinctBranches = 0;
        for (Luau::TypeId opt : uni->options)
        {
            Luau::TypeId f = Luau::follow(opt);
            if (Luau::get<Luau::PrimitiveType>(f) && Luau::get<Luau::PrimitiveType>(f)->type == Luau::PrimitiveType::NilType)
                continue;
            std::vector<PropertyOrigin> branch;
            collectOriginsFromType(f, propName, fallbackModule, branch, sawMultipleUnrelated, visited, depth + 1, sawBuiltin);
            if (!branch.empty())
            {
                distinctBranches++;
                for (const auto& b : branch)
                    pushUniqueOrigin(out, b);
            }
        }
        if (distinctBranches > 1)
            sawMultipleUnrelated = true;
        return;
    }
}

// Returns true if `propName` already exists as a named property on `ty` (checking tables,
// metatables + `__index`, extern types, intersections, and unions).
bool typeHasProperty(Luau::TypeId ty, const std::string& propName, std::unordered_set<const void*>& visited, int depth = 0)
{
    if (!ty || depth > 16)
        return false;
    ty = Luau::follow(ty);
    if (!visited.insert(static_cast<const void*>(ty)).second)
        return false;

    if (const auto* tbl = Luau::get<Luau::TableType>(ty))
        return tbl->props.find(propName) != tbl->props.end();

    if (const auto* mt = Luau::get<Luau::MetatableType>(ty))
    {
        if (typeHasProperty(mt->table, propName, visited, depth + 1))
            return true;
        Luau::TypeId meta = Luau::follow(mt->metatable);
        if (const auto* metaTbl = Luau::get<Luau::TableType>(meta))
        {
            auto idx = metaTbl->props.find("__index");
            if (idx != metaTbl->props.end() && idx->second.readTy)
                return typeHasProperty(*idx->second.readTy, propName, visited, depth + 1);
        }
        return false;
    }

    if (const auto* ext = Luau::get<Luau::ExternType>(ty))
    {
        const Luau::ExternType* cur = ext;
        int hops = 0;
        while (cur && hops < 16)
        {
            if (cur->props.find(propName) != cur->props.end())
                return true;
            if (!cur->parent)
                break;
            cur = Luau::get<Luau::ExternType>(Luau::follow(*cur->parent));
            hops++;
        }
        return false;
    }

    if (const auto* inter = Luau::get<Luau::IntersectionType>(ty))
    {
        for (Luau::TypeId part : inter->parts)
        {
            if (typeHasProperty(part, propName, visited, depth + 1))
                return true;
        }
        return false;
    }

    if (const auto* uni = Luau::get<Luau::UnionType>(ty))
    {
        for (Luau::TypeId opt : uni->options)
        {
            if (typeHasProperty(opt, propName, visited, depth + 1))
                return true;
        }
        return false;
    }

    return false;
}

// Checks whether `propName` on `q->propOrigins` is exported on `checked.returnType`.
bool isPropertyOnModuleReturn(
    const Luau::Module& checked,
    const std::string& moduleName,
    const std::string& propName,
    const std::vector<PropertyOrigin>& targetOrigins
)
{
    if (!checked.returnType)
        return false;
    auto [retTypes, tail] = Luau::flatten(checked.returnType);
    if (retTypes.empty())
        return false;
    std::vector<PropertyOrigin> retOrigins;
    bool multi = false;
    std::unordered_set<const void*> visited;
    collectOriginsFromType(retTypes[0], propName, moduleName, retOrigins, multi, visited);
    for (const auto& r : retOrigins)
    {
        for (const auto& t : targetOrigins)
        {
            if (r.matches(t))
                return true;
        }
    }
    return false;
}

void collectFunctionOrigin(const Luau::Module& checked, const Luau::AstExpr* expr, std::vector<PropertyOrigin>& out)
{
    if (!expr)
        return;
    const Luau::TypeId* ty = checked.astTypes.find(expr);
    if (!ty)
        return;
    const auto* fn = Luau::get<Luau::FunctionType>(Luau::follow(*ty));
    if (fn && fn->definition && fn->definition->definitionModuleName && isValidLoc(fn->definition->originalNameLocation))
    {
        PropertyOrigin o;
        o.fnModule = *fn->definition->definitionModuleName;
        o.fnOrigLoc = fn->definition->originalNameLocation;
        pushUniqueOrigin(out, o);
    }
}

// Checks whether `call` is `component("CompName", propsTable)` and returns `CompName` +
// the string-literal argument + props table expression.
struct ComponentDeclMatch
{
    std::string name;
    Luau::AstExprConstantString* nameArg = nullptr;
    Luau::AstExprTable* propsTable = nullptr;
};

std::optional<ComponentDeclMatch> matchComponentCall(const Luau::AstExprCall* call)
{
    if (!call || !call->func || call->args.size < 1)
        return std::nullopt;
    auto* g = call->func->as<Luau::AstExprGlobal>();
    if (!g || std::strcmp(g->name.value, "component") != 0)
        return std::nullopt;
    auto* str = call->args.data[0] ? call->args.data[0]->as<Luau::AstExprConstantString>() : nullptr;
    if (!str)
        return std::nullopt;
    ComponentDeclMatch m;
    m.name.assign(str->value.data, str->value.size);
    m.nameArg = str;
    if (call->args.size >= 2 && call->args.data[1])
        m.propsTable = call->args.data[1]->as<Luau::AstExprTable>();
    return m;
}

// Checks whether `call` is `system("SysName", hooksTable)`.
struct SystemDeclMatch
{
    std::string name;
    Luau::AstExprTable* hooksTable = nullptr;
};

std::optional<SystemDeclMatch> matchSystemCall(const Luau::AstExprCall* call)
{
    if (!call || !call->func || call->args.size < 2)
        return std::nullopt;
    auto* g = call->func->as<Luau::AstExprGlobal>();
    if (!g || std::strcmp(g->name.value, "system") != 0)
        return std::nullopt;
    auto* str = call->args.data[0] ? call->args.data[0]->as<Luau::AstExprConstantString>() : nullptr;
    auto* tbl = call->args.data[1] ? call->args.data[1]->as<Luau::AstExprTable>() : nullptr;
    if (!str || !tbl)
        return std::nullopt;
    SystemDeclMatch m;
    m.name.assign(str->value.data, str->value.size);
    m.hooksTable = tbl;
    return m;
}

// Resolves a type reference `(prefix, name)` in `scope` of `module` to `(defModule, aliasLoc, exported, isBuiltin)`.
struct ResolvedTypeRef
{
    std::string defModule;
    Luau::Location aliasLoc;
    bool exported = false;
    bool isBuiltin = false;
};

std::optional<ResolvedTypeRef> resolveTypeInScope(
    Luau::Frontend& frontend,
    const std::string& curModule,
    const Luau::ScopePtr& startScope,
    const std::optional<std::string>& prefix,
    const std::string& typeName
)
{
    if (prefix && !prefix->empty())
    {
        for (Luau::ScopePtr s = startScope; s; s = s->parent)
        {
            auto imp = s->importedModules.find(*prefix);
            if (imp != s->importedModules.end())
            {
                const std::string& targetMod = imp->second;
                Luau::ModulePtr target = frontend.moduleResolver.getModule(targetMod);
                if (!target)
                {
                    frontend.check(targetMod);
                    target = frontend.moduleResolver.getModule(targetMod);
                }
                if (target && target->hasModuleScope())
                {
                    Luau::ScopePtr modScope = target->getModuleScope();
                    if (modScope->exportedTypeBindings.count(typeName))
                    {
                        ResolvedTypeRef r;
                        r.defModule = targetMod;
                        r.exported = true;
                        r.isBuiltin = isBuiltinModule(targetMod);
                        if (auto locIt = modScope->typeAliasNameLocations.find(typeName);
                            locIt != modScope->typeAliasNameLocations.end())
                            r.aliasLoc = locIt->second;
                        return r;
                    }
                }
                return std::nullopt;
            }
        }
        return std::nullopt;
    }

    for (Luau::ScopePtr s = startScope; s; s = s->parent)
    {
        bool isExp = s->exportedTypeBindings.count(typeName) > 0;
        bool isPriv = s->privateTypeBindings.count(typeName) > 0;
        if (isExp || isPriv)
        {
            ResolvedTypeRef r;
            if (s->builtinTypeNames.contains(typeName))
            {
                r.isBuiltin = true;
                return r;
            }
            if (auto locIt = s->typeAliasNameLocations.find(typeName); locIt != s->typeAliasNameLocations.end())
            {
                r.defModule = curModule;
                r.aliasLoc = locIt->second;
                r.exported = isExp;
                r.isBuiltin = false;
                return r;
            }
            // Defined in global scope (`@luau` / `@ofelia` definitions).
            r.isBuiltin = true;
            return r;
        }
    }
    return std::nullopt;
}

// Finds the most specific (smallest-span) AST target under cursor `pos`.
struct CursorHit
{
    enum class Kind
    {
        None,
        Local,
        Global,
        IndexName,
        RecordKey,
        IndexString,
        TypeAliasName,
        TypeRefPrefix,
        TypeRefName,
        TypeTableProp,
        ComponentName,
    };

    Kind kind = Kind::None;
    Luau::Location loc;
    const Luau::AstLocal* local = nullptr;
    const Luau::AstExprGlobal* global = nullptr;
    const Luau::AstExprIndexName* indexName = nullptr;
    const Luau::AstExprTable* tableExpr = nullptr;
    const Luau::AstExprIndexExpr* indexExpr = nullptr;
    const Luau::AstStatFunction* statFunc = nullptr;
    const Luau::AstStatTypeAlias* typeAlias = nullptr;
    const Luau::AstTypeReference* typeRef = nullptr;
    const Luau::AstTypeTable* typeTable = nullptr;
    std::string propName;
    std::string componentName;
    std::string systemName;
};

struct CursorFinder : Luau::AstVisitor
{
    Luau::Position pos{0, 0};
    bool closed = false;
    CursorHit best;
    const Luau::AstStatFunction* activeStatFunc = nullptr;
    const Luau::AstStatTypeAlias* activeTypeAlias = nullptr;
    std::string activeComponentName;
    const Luau::AstExprTable* activeComponentTable = nullptr;
    std::string activeSystemName;
    const Luau::AstExprTable* activeSystemTable = nullptr;
    std::unordered_set<const Luau::AstLocal*> implicitSelfLocals;

    bool visit(Luau::AstType*) override
    {
        return true;
    }

    bool visit(Luau::AstTypePack*) override
    {
        return true;
    }

    void consider(const CursorHit& candidate)
    {
        if (!locContains(candidate.loc, pos, closed))
            return;
        if (best.kind == CursorHit::Kind::None || locSpan(candidate.loc) <= locSpan(best.loc))
            best = candidate;
    }

    void considerLocal(const Luau::AstLocal* loc)
    {
        if (!loc || !isValidLoc(loc->location))
            return;
        CursorHit h;
        h.kind = CursorHit::Kind::Local;
        h.loc = loc->location;
        h.local = loc;
        consider(h);
    }

    bool visit(Luau::AstStatLocal* node) override
    {
        for (Luau::AstLocal* v : node->vars)
            considerLocal(v);
        return true;
    }

    bool visit(Luau::AstStatLocalFunction* node) override
    {
        considerLocal(node->name);
        return true;
    }

    bool visit(Luau::AstStatFor* node) override
    {
        considerLocal(node->var);
        return true;
    }

    bool visit(Luau::AstStatForIn* node) override
    {
        for (Luau::AstLocal* v : node->vars)
            considerLocal(v);
        return true;
    }

    bool visit(Luau::AstStatClass* node) override
    {
        considerLocal(node->name);
        return true;
    }

    bool visit(Luau::AstExprFunction* node) override
    {
        if (node->self)
            implicitSelfLocals.insert(node->self);
        for (Luau::AstLocal* arg : node->args)
            considerLocal(arg);
        return true;
    }

    bool visit(Luau::AstExprLocal* node) override
    {
        CursorHit h;
        h.kind = CursorHit::Kind::Local;
        h.loc = node->location;
        h.local = node->local;
        consider(h);
        return true;
    }

    bool visit(Luau::AstExprGlobal* node) override
    {
        CursorHit h;
        h.kind = CursorHit::Kind::Global;
        h.loc = node->location;
        h.global = node;
        consider(h);
        return true;
    }

    bool visit(Luau::AstStatFunction* node) override
    {
        const Luau::AstStatFunction* prev = activeStatFunc;
        activeStatFunc = node;
        if (node->name)
            node->name->visit(this);
        activeStatFunc = prev;
        if (node->func)
            node->func->visit(this);
        return false;
    }

    bool visit(Luau::AstExprIndexName* node) override
    {
        if (locContains(node->indexLocation, pos, closed))
        {
            CursorHit h;
            h.kind = CursorHit::Kind::IndexName;
            h.loc = node->indexLocation;
            h.indexName = node;
            if (activeStatFunc && activeStatFunc->name == node)
                h.statFunc = activeStatFunc;
            h.propName = node->index.value;
            consider(h);
        }
        return true;
    }

    bool visit(Luau::AstExprIndexExpr* node) override
    {
        if (auto* str = node->index ? node->index->as<Luau::AstExprConstantString>() : nullptr)
        {
            if (locContains(str->location, pos, closed))
            {
                CursorHit h;
                h.kind = CursorHit::Kind::IndexString;
                h.loc = stringInnerLoc(str->location);
                h.indexExpr = node;
                h.propName.assign(str->value.data, str->value.size);
                consider(h);
            }
        }
        return true;
    }

    bool visit(Luau::AstExprCall* node) override
    {
        auto comp = matchComponentCall(node);
        if (comp)
        {
            if (locContains(comp->nameArg->location, pos, closed))
            {
                CursorHit h;
                h.kind = CursorHit::Kind::ComponentName;
                h.loc = stringInnerLoc(comp->nameArg->location);
                h.componentName = comp->name;
                consider(h);
            }
            std::string prevName = activeComponentName;
            const Luau::AstExprTable* prevTbl = activeComponentTable;
            activeComponentName = comp->name;
            activeComponentTable = comp->propsTable;
            node->func->visit(this);
            for (Luau::AstExpr* arg : node->args)
                arg->visit(this);
            activeComponentName = std::move(prevName);
            activeComponentTable = prevTbl;
            return false;
        }
        if (auto sys = matchSystemCall(node))
        {
            std::string prevSys = activeSystemName;
            const Luau::AstExprTable* prevSysTbl = activeSystemTable;
            activeSystemName = sys->name;
            activeSystemTable = sys->hooksTable;
            node->func->visit(this);
            for (Luau::AstExpr* arg : node->args)
                arg->visit(this);
            activeSystemName = std::move(prevSys);
            activeSystemTable = prevSysTbl;
            return false;
        }
        return true;
    }

    bool visit(Luau::AstExprTable* node) override
    {
        for (const auto& item : node->items)
        {
            if (item.kind == Luau::AstExprTable::Item::Kind::Record && item.key)
            {
                if (auto* str = item.key->as<Luau::AstExprConstantString>())
                {
                    if (locContains(str->location, pos, closed))
                    {
                        CursorHit h;
                        h.kind = CursorHit::Kind::RecordKey;
                        h.loc = str->location;
                        h.tableExpr = node;
                        h.propName.assign(str->value.data, str->value.size);
                        if (node == activeComponentTable)
                            h.componentName = activeComponentName;
                        if (node == activeSystemTable)
                            h.systemName = activeSystemName;
                        consider(h);
                    }
                }
            }
        }
        return true;
    }

    bool visit(Luau::AstStatTypeAlias* node) override
    {
        if (locContains(node->nameLocation, pos, closed))
        {
            CursorHit h;
            h.kind = CursorHit::Kind::TypeAliasName;
            h.loc = node->nameLocation;
            h.typeAlias = node;
            consider(h);
        }
        const Luau::AstStatTypeAlias* prev = activeTypeAlias;
        activeTypeAlias = node;
        if (node->type)
            node->type->visit(this);
        activeTypeAlias = prev;
        return false;
    }

    bool visit(Luau::AstTypeReference* node) override
    {
        if (node->prefixLocation && locContains(*node->prefixLocation, pos, closed))
        {
            CursorHit h;
            h.kind = CursorHit::Kind::TypeRefPrefix;
            h.loc = *node->prefixLocation;
            h.typeRef = node;
            consider(h);
        }
        if (locContains(node->nameLocation, pos, closed))
        {
            CursorHit h;
            h.kind = CursorHit::Kind::TypeRefName;
            h.loc = node->nameLocation;
            h.typeRef = node;
            consider(h);
        }
        return true;
    }

    bool visit(Luau::AstTypeTable* node) override
    {
        for (const auto& prop : node->props)
        {
            if (locContains(prop.location, pos, closed))
            {
                CursorHit h;
                h.kind = CursorHit::Kind::TypeTableProp;
                h.loc = prop.location;
                h.typeTable = node;
                h.typeAlias = activeTypeAlias;
                h.propName = prop.name.value;
                consider(h);
            }
        }
        return true;
    }
};

struct RawRef
{
    Luau::Location loc;
    uint32_t kind;
};

void addUniqueRef(std::vector<RawRef>& refs, const Luau::Location& loc, uint32_t kind)
{
    if (!isValidLoc(loc))
        return;
    for (auto& existing : refs)
    {
        if (existing.loc == loc)
        {
            if (kind < existing.kind)
                existing.kind = kind;
            return;
        }
    }
    refs.push_back(RawRef{loc, kind});
}

} // namespace

// Short-lived query handle valid strictly inside one `Analysis::references` call.
// Never stored on `EngineAnalysis`, never persisted across `Frontend` mutations, and
// raw `AstLocal*` pointers are never exposed over FFI (ADR 0128).
struct EngineSymbolQuery
{
    uint32_t kind = SYM_LOCAL;
    std::string symbolName;
    std::string sourceModule;
    std::string definitionModule;
    Luau::Location definitionLoc;
    Luau::Location cursorLoc;
    std::string componentName;
    bool exported = false;
    bool ambiguous = false;
    bool needsAllModules = false;
    bool serializedComponentProp = false;
    bool engineHook = false;
    bool builtinOrigin = false;
    bool implicitSelf = false;
    bool isComponentCustomMember = false;

    // Valid strictly for `sourceModule` within the current Frontend snapshot when `kind == SYM_LOCAL`.
    const Luau::AstLocal* targetLocal = nullptr;
    // Canonical property origins when `kind == SYM_PROPERTY`.
    std::vector<PropertyOrigin> propOrigins;
    // Candidate defining modules for Rust's `ModuleIndex::transitive_dependents`.
    std::vector<std::string> originModules;
};

struct EngineReference
{
    uint32_t line;
    uint32_t column;
    uint32_t end_line;
    uint32_t end_column;
    uint32_t kind;
};

namespace
{

void addOriginModule(EngineSymbolQuery& q, const std::string& mod)
{
    if (mod.empty() || isBuiltinModule(mod))
        return;
    if (std::find(q.originModules.begin(), q.originModules.end(), mod) == q.originModules.end())
        q.originModules.push_back(mod);
}

// If any resolved table origin matches the props table of a `component("CompName", { ... })`
// declaration in `root`, also attach `ExternType("CompName")` so cross-file `entity.CompName.prop`
// accesses link symmetrically with `self.prop` and `{ prop = ... }`.
struct ComponentTableScanner : Luau::AstVisitor
{
    const std::string& moduleName;
    std::vector<PropertyOrigin>& origins;
    bool& needsAllModules;

    ComponentTableScanner(const std::string& moduleName, std::vector<PropertyOrigin>& origins, bool& needsAllModules)
        : moduleName(moduleName)
        , origins(origins)
        , needsAllModules(needsAllModules)
    {
    }

    bool visit(Luau::AstExprCall* node) override
    {
        if (auto comp = matchComponentCall(node); comp && comp->propsTable)
        {
            for (size_t i = 0; i < origins.size(); ++i)
            {
                if (origins[i].module == moduleName && origins[i].tableLoc == comp->propsTable->location)
                {
                    PropertyOrigin ext;
                    ext.externName = comp->name;
                    pushUniqueOrigin(origins, ext);
                    needsAllModules = true;
                    break;
                }
            }
        }
        return true;
    }
};

// Collects `component("CompName", propsTable)` bindings in a module (both props table
// locations and the local variable `local Door = component("Door", ...)`) so queries
// on `entity.Door.speed`, `self.speed`, `{ speed = ... }`, and custom hooks `Door.open`
// link symmetrically and scan all project scripts for `send`/`after`/`every` matches.
struct ComponentBindingMap : Luau::AstVisitor
{
    std::vector<std::pair<Luau::Location, std::string>> tables;
    std::unordered_map<const Luau::AstLocal*, std::string> vars;

    bool visit(Luau::AstStatLocal* node) override
    {
        size_t n = node->vars.size < node->values.size ? node->vars.size : node->values.size;
        for (size_t i = 0; i < n; ++i)
        {
            if (auto* call = node->values.data[i] ? node->values.data[i]->as<Luau::AstExprCall>() : nullptr)
            {
                if (auto comp = matchComponentCall(call); comp && node->vars.data[i])
                    vars.emplace(node->vars.data[i], comp->name);
            }
        }
        return true;
    }

    bool visit(Luau::AstExprCall* node) override
    {
        if (auto comp = matchComponentCall(node); comp && comp->propsTable)
            tables.emplace_back(comp->propsTable->location, comp->name);
        return true;
    }
};

struct ReferenceCollector : Luau::AstVisitor
{
    Luau::Frontend& frontend;
    const EngineSymbolQuery& query;
    const std::string& moduleName;
    const Luau::Module& checked;
    std::vector<RawRef>& out;

    // Tracks expressions currently sitting on the LHS of an assignment / function def.
    std::unordered_set<const Luau::AstExpr*> writeTargets;
    const Luau::AstStatFunction* activeStatFunc = nullptr;
    const Luau::AstExprTable* activeComponentTable = nullptr;
    std::string activeComponentName;
    std::vector<std::pair<Luau::Location, std::string>> componentTables;
    std::unordered_map<const Luau::AstLocal*, std::string> componentVars;

    ReferenceCollector(
        Luau::Frontend& frontend,
        const EngineSymbolQuery& query,
        const std::string& moduleName,
        const Luau::Module& checked,
        std::vector<RawRef>& out
    )
        : frontend(frontend)
        , query(query)
        , moduleName(moduleName)
        , checked(checked)
        , out(out)
    {
    }

    bool visit(Luau::AstType*) override
    {
        return true;
    }

    bool visit(Luau::AstTypePack*) override
    {
        return true;
    }

    bool matchesAnyPropOrigin(const std::vector<PropertyOrigin>& found) const
    {
        for (const auto& f : found)
        {
            for (const auto& t : query.propOrigins)
            {
                if (f.matches(t))
                    return true;
                if (t.hasExtern() && f.module == moduleName && isValidLoc(f.tableLoc))
                {
                    for (const auto& ct : componentTables)
                    {
                        if (ct.first == f.tableLoc && ct.second == t.externName)
                            return true;
                    }
                }
            }
        }
        return false;
    }

    bool visit(Luau::AstStatAssign* node) override
    {
        for (Luau::AstExpr* lhs : node->vars)
            writeTargets.insert(lhs);
        return true;
    }

    bool visit(Luau::AstStatCompoundAssign* node) override
    {
        writeTargets.insert(node->var);
        return true;
    }

    bool visit(Luau::AstStatFunction* node) override
    {
        writeTargets.insert(node->name);
        const Luau::AstStatFunction* prev = activeStatFunc;
        activeStatFunc = node;
        if (node->name)
            node->name->visit(this);
        activeStatFunc = prev;
        if (node->func)
            node->func->visit(this);
        return false;
    }

    bool visit(Luau::AstStatLocal* node) override
    {
        if (query.kind == SYM_LOCAL && moduleName == query.sourceModule)
        {
            for (Luau::AstLocal* v : node->vars)
            {
                if (v == query.targetLocal)
                    addUniqueRef(out, v->location, REF_DEFINITION);
            }
        }
        return true;
    }

    bool visit(Luau::AstStatLocalFunction* node) override
    {
        if (query.kind == SYM_LOCAL && moduleName == query.sourceModule && node->name == query.targetLocal)
            addUniqueRef(out, node->name->location, REF_DEFINITION);
        return true;
    }

    bool visit(Luau::AstStatFor* node) override
    {
        if (query.kind == SYM_LOCAL && moduleName == query.sourceModule && node->var == query.targetLocal)
            addUniqueRef(out, node->var->location, REF_DEFINITION);
        return true;
    }

    bool visit(Luau::AstStatForIn* node) override
    {
        if (query.kind == SYM_LOCAL && moduleName == query.sourceModule)
        {
            for (Luau::AstLocal* v : node->vars)
            {
                if (v == query.targetLocal)
                    addUniqueRef(out, v->location, REF_DEFINITION);
            }
        }
        return true;
    }

    bool visit(Luau::AstStatClass* node) override
    {
        if (query.kind == SYM_LOCAL && moduleName == query.sourceModule && node->name == query.targetLocal)
            addUniqueRef(out, node->name->location, REF_DEFINITION);
        return true;
    }

    // Tracks expected table type propagated from enclosing `setmetatable(tbl, mt)` inside a
    // typed `return` or expected-type context so `return setmetatable({ count = 0 }, C)` links
    // cleanly to `export type C = typeof(setmetatable({ count = 0 }, C))`.
    std::unordered_map<const Luau::AstExprTable*, Luau::TypeId> setmetatableExpected;
    std::vector<Luau::TypeId> returnTypeStack;

    bool visit(Luau::AstExprFunction* node) override
    {
        Luau::TypeId retTy = nullptr;
        if (const Luau::TypeId* fnTy = checked.astTypes.find(node))
        {
            if (const auto* fn = Luau::get<Luau::FunctionType>(Luau::follow(*fnTy)))
            {
                auto [rets, _tail] = Luau::flatten(fn->retTypes);
                if (!rets.empty())
                    retTy = rets[0];
            }
        }
        returnTypeStack.push_back(retTy);
        if (query.kind == SYM_LOCAL && moduleName == query.sourceModule)
        {
            for (Luau::AstLocal* arg : node->args)
            {
                if (arg == query.targetLocal)
                    addUniqueRef(out, arg->location, REF_DEFINITION);
            }
        }
        if (node->returnAnnotation)
            node->returnAnnotation->visit(this);
        for (Luau::AstLocal* arg : node->args)
        {
            if (arg && arg->annotation)
                arg->annotation->visit(this);
        }
        if (node->body)
            node->body->visit(this);
        returnTypeStack.pop_back();
        return false;
    }

    bool visit(Luau::AstStatReturn* node) override
    {
        if (!returnTypeStack.empty() && returnTypeStack.back() && node->list.size >= 1)
        {
            if (auto* call = node->list.data[0] ? node->list.data[0]->as<Luau::AstExprCall>() : nullptr)
            {
                if (auto* g = call->func ? call->func->as<Luau::AstExprGlobal>() : nullptr)
                {
                    if (std::strcmp(g->name.value, "setmetatable") == 0 && call->args.size >= 1)
                    {
                        if (auto* tbl = call->args.data[0] ? call->args.data[0]->as<Luau::AstExprTable>() : nullptr)
                            setmetatableExpected[tbl] = returnTypeStack.back();
                    }
                }
            }
        }
        return true;
    }

    bool visit(Luau::AstExprLocal* node) override
    {
        if (query.kind == SYM_LOCAL && moduleName == query.sourceModule && node->local == query.targetLocal)
        {
            uint32_t rk = writeTargets.count(node) ? REF_WRITE : REF_READ;
            addUniqueRef(out, node->location, rk);
        }
        return true;
    }

    bool visit(Luau::AstExprGlobal* node) override
    {
        if (query.symbolName != node->name.value)
            return true;
        if (query.kind == SYM_GLOBAL && moduleName == query.sourceModule)
        {
            uint32_t rk = writeTargets.count(node) ? REF_WRITE : REF_READ;
            if (rk == REF_WRITE && isValidLoc(query.definitionLoc) && node->location == query.definitionLoc)
                rk = REF_DEFINITION;
            addUniqueRef(out, node->location, rk);
        }
        else if (query.kind == SYM_BUILTIN || query.kind == SYM_COMPONENT)
        {
            uint32_t rk = writeTargets.count(node) ? REF_WRITE : REF_READ;
            addUniqueRef(out, node->location, rk);
        }
        return true;
    }

    bool visit(Luau::AstExprIndexName* node) override
    {
        if (query.symbolName != node->index.value)
            return true;
        if (query.kind == SYM_PROPERTY)
        {
            std::vector<PropertyOrigin> found;
            bool multi = false;
            std::unordered_set<const void*> visited;
            if (const Luau::TypeId* objTy = checked.astTypes.find(node->expr))
                collectOriginsFromType(*objTy, query.symbolName, moduleName, found, multi, visited);
            collectFunctionOrigin(checked, node, found);
            if (activeStatFunc && activeStatFunc->name == node)
                collectFunctionOrigin(checked, activeStatFunc->func, found);
            if (auto* l = node->expr ? node->expr->as<Luau::AstExprLocal>() : nullptr)
            {
                auto it = componentVars.find(l->local);
                if (it != componentVars.end())
                {
                    PropertyOrigin co;
                    co.module = moduleName;
                    co.tableLoc = l->local->location;
                    co.propLoc = node->indexLocation;
                    co.externName = it->second;
                    pushUniqueOrigin(found, co);
                }
            }
            if (matchesAnyPropOrigin(found))
            {
                uint32_t rk = writeTargets.count(node) ? REF_WRITE : REF_READ;
                for (const auto& o : query.propOrigins)
                {
                    if ((o.hasProp() && o.module == moduleName && o.propLoc == node->indexLocation) ||
                        (o.hasFn() && o.fnModule == moduleName && o.fnOrigLoc == node->indexLocation))
                    {
                        rk = REF_DEFINITION;
                        break;
                    }
                }
                addUniqueRef(out, node->indexLocation, rk);
            }
        }
        else if (query.kind == SYM_COMPONENT)
        {
            // Match `self.Door` / `entity.Door` (property on `ScriptSelf` or `Entity`).
            if (const Luau::TypeId* objTy = checked.astTypes.find(node->expr))
            {
                std::vector<PropertyOrigin> found;
                bool multi = false;
                std::unordered_set<const void*> visited;
                collectOriginsFromType(*objTy, query.symbolName, moduleName, found, multi, visited);
                if (!found.empty())
                {
                    uint32_t rk = writeTargets.count(node) ? REF_WRITE : REF_READ;
                    addUniqueRef(out, node->indexLocation, rk);
                }
            }
        }
        return true;
    }

    bool visit(Luau::AstExprIndexExpr* node) override
    {
        // Dynamic string indexing (`t["foo"]`): reported separately as PotentialDynamic.
        if (auto* str = node->index ? node->index->as<Luau::AstExprConstantString>() : nullptr)
        {
            if (str->value.size == query.symbolName.size() &&
                std::memcmp(str->value.data, query.symbolName.data(), str->value.size) == 0)
            {
                if (query.kind == SYM_PROPERTY || query.kind == SYM_COMPONENT || query.kind == SYM_GLOBAL)
                {
                    // Avoid false positives when the object is statically known to be an
                    // unrelated table that does not match our origins and is not `any`.
                    bool relevant = true;
                    if (query.kind == SYM_PROPERTY)
                    {
                        if (const Luau::TypeId* objTy = checked.astTypes.find(node->expr))
                        {
                            Luau::TypeId f = Luau::follow(*objTy);
                            if (Luau::get<Luau::TableType>(f) || Luau::get<Luau::ExternType>(f))
                            {
                                std::vector<PropertyOrigin> found;
                                bool multi = false;
                                std::unordered_set<const void*> visited;
                                collectOriginsFromType(f, query.symbolName, moduleName, found, multi, visited);
                                relevant = found.empty() || matchesAnyPropOrigin(found);
                            }
                        }
                    }
                    if (relevant)
                        addUniqueRef(out, stringInnerLoc(str->location), REF_POTENTIAL_DYNAMIC);
                }
            }
        }
        return true;
    }

    bool visit(Luau::AstExprCall* node) override
    {
        // 1. Engine hook/message dynamic calls: `e:send("hook")` and `self:after(t, "hook")` / `self:every(t, "hook")`.
        if (auto* idx = node->func ? node->func->as<Luau::AstExprIndexName>() : nullptr)
        {
            const char* callee = idx->index.value;
            auto checkStringArg = [&](size_t argIdx)
            {
                if (node->args.size > argIdx && node->args.data[argIdx])
                {
                    if (auto* str = node->args.data[argIdx]->as<Luau::AstExprConstantString>())
                    {
                        if (str->value.size == query.symbolName.size() &&
                            std::memcmp(str->value.data, query.symbolName.data(), str->value.size) == 0)
                        {
                            if (query.kind == SYM_PROPERTY || query.kind == SYM_LOCAL || query.kind == SYM_GLOBAL)
                                addUniqueRef(out, stringInnerLoc(str->location), REF_POTENTIAL_DYNAMIC);
                        }
                    }
                }
            };
            if (std::strcmp(callee, "send") == 0)
                checkStringArg(0);
            else if (std::strcmp(callee, "after") == 0 || std::strcmp(callee, "every") == 0)
                checkStringArg(1);
        }

        // 2. `component("CompName", { ... })` declaration tracking.
        auto comp = matchComponentCall(node);
        if (comp)
        {
            if (query.kind == SYM_COMPONENT && comp->name == query.symbolName)
                addUniqueRef(out, stringInnerLoc(comp->nameArg->location), REF_DEFINITION);
            std::string prevName = activeComponentName;
            const Luau::AstExprTable* prevTbl = activeComponentTable;
            activeComponentName = comp->name;
            activeComponentTable = comp->propsTable;
            node->func->visit(this);
            for (Luau::AstExpr* arg : node->args)
                arg->visit(this);
            activeComponentName = std::move(prevName);
            activeComponentTable = prevTbl;
            return false;
        }
        return true;
    }

    bool visit(Luau::AstExprTable* node) override
    {
        if (query.kind == SYM_PROPERTY)
        {
            for (const auto& item : node->items)
            {
                if (item.kind == Luau::AstExprTable::Item::Kind::Record && item.key)
                {
                    auto* str = item.key->as<Luau::AstExprConstantString>();
                    if (!str || str->value.size != query.symbolName.size() ||
                        std::memcmp(str->value.data, query.symbolName.data(), str->value.size) != 0)
                        continue;

                    std::vector<PropertyOrigin> found;
                    bool multi = false;
                    std::unordered_set<const void*> visited;
                    if (const Luau::TypeId* ty = checked.astTypes.find(node))
                        collectOriginsFromType(*ty, query.symbolName, moduleName, found, multi, visited);
                    if (const Luau::TypeId* expTy = checked.astExpectedTypes.find(node))
                        collectOriginsFromType(*expTy, query.symbolName, moduleName, found, multi, visited);
                    if (auto smIt = setmetatableExpected.find(node); smIt != setmetatableExpected.end())
                        collectOriginsFromType(smIt->second, query.symbolName, moduleName, found, multi, visited);
                    if (node == activeComponentTable && !activeComponentName.empty())
                    {
                        PropertyOrigin ext;
                        ext.externName = activeComponentName;
                        pushUniqueOrigin(found, ext);
                    }
                    // Also check function value origin for re-exports `{ double = Math.double }`.
                    collectFunctionOrigin(checked, item.value, found);

                    if (matchesAnyPropOrigin(found))
                    {
                        uint32_t rk = REF_WRITE;
                        for (const auto& o : query.propOrigins)
                        {
                            if (o.hasProp() && o.module == moduleName && o.propLoc == str->location)
                            {
                                rk = REF_DEFINITION;
                                break;
                            }
                        }
                        addUniqueRef(out, str->location, rk);
                    }
                }
            }
        }
        return true;
    }

    bool visit(Luau::AstStatTypeAlias* node) override
    {
        if (query.kind == SYM_TYPE && moduleName == query.definitionModule &&
            query.symbolName == node->name.value && node->nameLocation == query.definitionLoc)
        {
            addUniqueRef(out, node->nameLocation, REF_DEFINITION);
        }
        return true;
    }

    bool visit(Luau::AstTypeReference* node) override
    {
        // Local module prefix (`Mod.Foo` -> `Mod`).
        if (query.kind == SYM_LOCAL && moduleName == query.sourceModule && node->prefix && node->prefixLocation)
        {
            if (node->prefixLocal == query.targetLocal)
            {
                addUniqueRef(out, *node->prefixLocation, REF_TYPE);
            }
            else if (!node->prefixLocal && query.symbolName == node->prefix->value)
            {
                // Fallback when parser didn't populate `prefixLocal`: check lexical binding in scope.
                Luau::ScopePtr scope = Luau::findScopeAtPosition(checked, node->prefixLocation->begin);
                for (Luau::ScopePtr s = scope; s; s = s->parent)
                {
                    auto it = s->bindings.find(Luau::Symbol(const_cast<Luau::AstLocal*>(query.targetLocal)));
                    if (it != s->bindings.end())
                    {
                        addUniqueRef(out, *node->prefixLocation, REF_TYPE);
                        break;
                    }
                }
            }
        }

        // User-defined or builtin/component type name.
        if (query.symbolName == node->name.value)
        {
            if (query.kind == SYM_TYPE)
            {
                Luau::ScopePtr scope = Luau::findScopeAtPosition(checked, node->nameLocation.begin);
                std::optional<std::string> pref;
                if (node->prefix)
                    pref = node->prefix->value;
                auto resolved = resolveTypeInScope(frontend, moduleName, scope, pref, query.symbolName);
                if (resolved && !resolved->isBuiltin && resolved->defModule == query.definitionModule &&
                    (!isValidLoc(query.definitionLoc) || !isValidLoc(resolved->aliasLoc) ||
                     resolved->aliasLoc == query.definitionLoc))
                {
                    addUniqueRef(out, node->nameLocation, REF_TYPE);
                }
            }
            else if (query.kind == SYM_COMPONENT || query.kind == SYM_BUILTIN)
            {
                if (!node->prefix)
                    addUniqueRef(out, node->nameLocation, REF_TYPE);
            }
        }
        return true;
    }

    bool visit(Luau::AstTypeTable* node) override
    {
        if (query.kind == SYM_PROPERTY)
        {
            for (const auto& prop : node->props)
            {
                if (query.symbolName != prop.name.value)
                    continue;
                std::vector<PropertyOrigin> found;
                bool multi = false;
                std::unordered_set<const void*> visited;
                if (const Luau::TypeId* ty = checked.astResolvedTypes.find(node))
                    collectOriginsFromType(*ty, query.symbolName, moduleName, found, multi, visited);
                // Also match directly by defining table/prop location.
                PropertyOrigin direct;
                direct.module = moduleName;
                direct.tableLoc = node->location;
                direct.propLoc = prop.location;
                pushUniqueOrigin(found, direct);
                if (matchesAnyPropOrigin(found))
                {
                    uint32_t rk = (moduleName == query.definitionModule && prop.location == query.definitionLoc)
                                      ? REF_DEFINITION
                                      : REF_TYPE;
                    addUniqueRef(out, prop.location, rk);
                }
            }
        }
        return true;
    }
};

// Checks whether a module declares `component(targetComp, ...)` and optionally defines
// `targetProp` as a record key in that component's props table.
struct ComponentDeclFinder : Luau::AstVisitor
{
    std::string targetComp;
    std::string targetProp;
    int result = 0; // 0 = none, 1 = component found, 2 = component + prop found

    bool visit(Luau::AstExprCall* node) override
    {
        if (auto comp = matchComponentCall(node); comp && comp->name == targetComp)
        {
            if (result < 1)
                result = 1;
            if (!targetProp.empty() && comp->propsTable)
            {
                for (const auto& item : comp->propsTable->items)
                {
                    if (item.kind == Luau::AstExprTable::Item::Kind::Record && item.key)
                    {
                        if (auto* str = item.key->as<Luau::AstExprConstantString>())
                        {
                            if (str->value.size == targetProp.size() &&
                                std::memcmp(str->value.data, targetProp.data(), str->value.size) == 0)
                            {
                                result = 2;
                                return false;
                            }
                        }
                    }
                }
            }
        }
        return true;
    }
};

// Maps table literals passed to `return setmetatable({ ... }, mt)` inside typed functions
// to the function's declared return type so OOP constructors link with `export type C = typeof(...)`.
struct SetmetatableReturnScanner : Luau::AstVisitor
{
    const Luau::Module& checked;
    std::vector<Luau::TypeId> returnTypeStack;
    std::unordered_map<const Luau::AstExprTable*, Luau::TypeId> expected;

    explicit SetmetatableReturnScanner(const Luau::Module& checked)
        : checked(checked)
    {
    }

    bool visit(Luau::AstExprFunction* node) override
    {
        Luau::TypeId retTy = nullptr;
        if (const Luau::TypeId* fnTy = checked.astTypes.find(node))
        {
            if (const auto* fn = Luau::get<Luau::FunctionType>(Luau::follow(*fnTy)))
            {
                auto [rets, _tail] = Luau::flatten(fn->retTypes);
                if (!rets.empty())
                    retTy = rets[0];
            }
        }
        returnTypeStack.push_back(retTy);
        if (node->body)
            node->body->visit(this);
        returnTypeStack.pop_back();
        return false;
    }

    bool visit(Luau::AstStatReturn* node) override
    {
        if (!returnTypeStack.empty() && returnTypeStack.back() && node->list.size >= 1)
        {
            if (auto* call = node->list.data[0] ? node->list.data[0]->as<Luau::AstExprCall>() : nullptr)
            {
                if (auto* g = call->func ? call->func->as<Luau::AstExprGlobal>() : nullptr)
                {
                    if (std::strcmp(g->name.value, "setmetatable") == 0 && call->args.size >= 1)
                    {
                        if (auto* tbl = call->args.data[0] ? call->args.data[0]->as<Luau::AstExprTable>() : nullptr)
                            expected[tbl] = returnTypeStack.back();
                    }
                }
            }
        }
        return true;
    }
};

// Detects direct same-scope / member / global collisions before editing.
struct CollisionScanner : Luau::AstVisitor
{
    const EngineSymbolQuery& query;
    const std::string& moduleName;
    const Luau::Module& checked;
    const std::string& newName;
    std::vector<std::pair<Luau::Location, std::string>> componentTables;
    std::unordered_map<const Luau::AstLocal*, std::string> componentVars;
    std::unordered_map<const Luau::AstExprTable*, Luau::TypeId> setmetatableExpected;
    const Luau::AstStatFunction* activeStatFunc = nullptr;
    const Luau::AstExprTable* activeComponentTable = nullptr;
    std::string activeComponentName;

    int kind = 0; // 0 = ok, 1 = member/type collision, 2 = scope/shadow/hook collision
    uint32_t line = 0;
    std::string detail;

    CollisionScanner(
        const EngineSymbolQuery& query,
        const std::string& moduleName,
        const Luau::Module& checked,
        const std::string& newName
    )
        : query(query)
        , moduleName(moduleName)
        , checked(checked)
        , newName(newName)
    {
    }

    bool visit(Luau::AstType*) override
    {
        return true;
    }

    bool visit(Luau::AstTypePack*) override
    {
        return true;
    }

    bool matchesAnyPropOrigin(const std::vector<PropertyOrigin>& found) const
    {
        for (const auto& f : found)
        {
            for (const auto& t : query.propOrigins)
            {
                if (f.matches(t))
                    return true;
                if (t.hasExtern() && f.module == moduleName && isValidLoc(f.tableLoc))
                {
                    for (const auto& ct : componentTables)
                    {
                        if (ct.first == f.tableLoc && ct.second == t.externName)
                            return true;
                    }
                }
            }
        }
        return false;
    }

    bool visit(Luau::AstStatBlock* block) override
    {
        if (kind != 0)
            return false;
        if (query.kind == SYM_LOCAL && moduleName == query.sourceModule && query.targetLocal)
        {
            // Check direct local declarations in this block for same-scope collision.
            bool containsTarget = false;
            std::vector<const Luau::AstLocal*> blockLocals;
            for (Luau::AstStat* st : block->body)
            {
                if (auto* loc = st->as<Luau::AstStatLocal>())
                {
                    for (Luau::AstLocal* v : loc->vars)
                    {
                        if (v)
                        {
                            blockLocals.push_back(v);
                            if (v == query.targetLocal)
                                containsTarget = true;
                        }
                    }
                }
                else if (auto* lfn = st->as<Luau::AstStatLocalFunction>())
                {
                    if (lfn->name)
                    {
                        blockLocals.push_back(lfn->name);
                        if (lfn->name == query.targetLocal)
                            containsTarget = true;
                    }
                }
                else if (auto* cls = st->as<Luau::AstStatClass>())
                {
                    if (cls->name)
                    {
                        blockLocals.push_back(cls->name);
                        if (cls->name == query.targetLocal)
                            containsTarget = true;
                    }
                }
            }
            if (containsTarget)
            {
                for (const Luau::AstLocal* v : blockLocals)
                {
                    if (v != query.targetLocal && newName == v->name.value)
                    {
                        kind = 2;
                        line = v->location.begin.line;
                        detail = "local '" + newName + "' is already declared in this scope";
                        return false;
                    }
                }
            }
        }
        return true;
    }

    bool visit(Luau::AstExprFunction* node) override
    {
        if (kind != 0)
            return false;
        if (query.kind == SYM_LOCAL && moduleName == query.sourceModule && query.targetLocal)
        {
            bool containsTarget = false;
            for (Luau::AstLocal* arg : node->args)
            {
                if (arg == query.targetLocal)
                    containsTarget = true;
            }
            if (containsTarget)
            {
                for (Luau::AstLocal* arg : node->args)
                {
                    if (arg && arg != query.targetLocal && newName == arg->name.value)
                    {
                        kind = 2;
                        line = arg->location.begin.line;
                        detail = "parameter '" + newName + "' is already declared in this function";
                        return false;
                    }
                }
                // Also check locals declared directly in the function's top block.
                if (node->body)
                {
                    for (Luau::AstStat* st : node->body->body)
                    {
                        if (auto* loc = st->as<Luau::AstStatLocal>())
                        {
                            for (Luau::AstLocal* v : loc->vars)
                            {
                                if (v && newName == v->name.value)
                                {
                                    kind = 2;
                                    line = v->location.begin.line;
                                    detail = "parameter '" + newName + "' would be shadowed by local in function body";
                                    return false;
                                }
                            }
                        }
                        else if (auto* lfn = st->as<Luau::AstStatLocalFunction>())
                        {
                            if (lfn->name && newName == lfn->name->name.value)
                            {
                                kind = 2;
                                line = lfn->name->location.begin.line;
                                detail = "parameter '" + newName + "' would be shadowed by local function in body";
                                return false;
                            }
                        }
                    }
                }
            }
        }
        return true;
    }

    bool visit(Luau::AstStatForIn* node) override
    {
        if (kind != 0)
            return false;
        if (query.kind == SYM_LOCAL && moduleName == query.sourceModule && query.targetLocal)
        {
            bool containsTarget = false;
            for (Luau::AstLocal* v : node->vars)
            {
                if (v == query.targetLocal)
                    containsTarget = true;
            }
            if (containsTarget)
            {
                for (Luau::AstLocal* v : node->vars)
                {
                    if (v && v != query.targetLocal && newName == v->name.value)
                    {
                        kind = 2;
                        line = v->location.begin.line;
                        detail = "loop variable '" + newName + "' is already declared in this for-in loop";
                        return false;
                    }
                }
            }
        }
        return true;
    }

    bool visit(Luau::AstExprGlobal* node) override
    {
        if (kind != 0)
            return false;
        if (query.kind == SYM_GLOBAL && moduleName == query.sourceModule && newName == node->name.value)
        {
            kind = 1;
            line = node->location.begin.line;
            detail = "module global '" + newName + "' already exists in this module";
            return false;
        }
        return true;
    }

    bool visit(Luau::AstStatFunction* node) override
    {
        if (kind != 0)
            return false;
        const Luau::AstStatFunction* prev = activeStatFunc;
        activeStatFunc = node;
        if (node->name)
            node->name->visit(this);
        activeStatFunc = prev;
        if (kind == 0 && node->func)
            node->func->visit(this);
        return false;
    }

    bool visit(Luau::AstExprCall* node) override
    {
        if (kind != 0)
            return false;
        if (auto comp = matchComponentCall(node))
        {
            std::string prevName = activeComponentName;
            const Luau::AstExprTable* prevTbl = activeComponentTable;
            activeComponentName = comp->name;
            activeComponentTable = comp->propsTable;
            node->func->visit(this);
            for (Luau::AstExpr* arg : node->args)
                arg->visit(this);
            activeComponentName = std::move(prevName);
            activeComponentTable = prevTbl;
            return false;
        }
        return true;
    }

    bool visit(Luau::AstExprIndexName* node) override
    {
        if (kind != 0 || query.kind != SYM_PROPERTY)
            return kind == 0;
        if (query.symbolName != node->index.value)
            return true;

        std::vector<PropertyOrigin> found;
        bool multi = false;
        std::unordered_set<const void*> visited;
        if (const Luau::TypeId* objTy = checked.astTypes.find(node->expr))
            collectOriginsFromType(*objTy, query.symbolName, moduleName, found, multi, visited);
        collectFunctionOrigin(checked, node, found);
        if (activeStatFunc && activeStatFunc->name == node)
            collectFunctionOrigin(checked, activeStatFunc->func, found);
        if (auto* l = node->expr ? node->expr->as<Luau::AstExprLocal>() : nullptr)
        {
            auto it = componentVars.find(l->local);
            if (it != componentVars.end())
            {
                PropertyOrigin co;
                co.module = moduleName;
                co.tableLoc = l->local->location;
                co.propLoc = node->indexLocation;
                co.externName = it->second;
                pushUniqueOrigin(found, co);
            }
        }
        if (matchesAnyPropOrigin(found))
        {
            if (const Luau::TypeId* objTy = checked.astTypes.find(node->expr))
            {
                std::unordered_set<const void*> checkVisited;
                if (typeHasProperty(*objTy, newName, checkVisited))
                {
                    kind = 1;
                    line = node->indexLocation.begin.line;
                    detail = "member '" + newName + "' already exists on target type";
                    return false;
                }
            }
        }
        return true;
    }

    bool visit(Luau::AstExprTable* node) override
    {
        if (kind != 0 || query.kind != SYM_PROPERTY)
            return kind == 0;
        bool hasMatchingTarget = false;
        bool hasNewNameKey = false;
        uint32_t newNameLine = node->location.begin.line;
        for (const auto& item : node->items)
        {
            if (item.kind == Luau::AstExprTable::Item::Kind::Record && item.key)
            {
                auto* str = item.key->as<Luau::AstExprConstantString>();
                if (!str)
                    continue;
                if (str->value.size == newName.size() && std::memcmp(str->value.data, newName.data(), str->value.size) == 0)
                {
                    hasNewNameKey = true;
                    newNameLine = str->location.begin.line;
                }
                if (str->value.size == query.symbolName.size() &&
                    std::memcmp(str->value.data, query.symbolName.data(), str->value.size) == 0)
                {
                    std::vector<PropertyOrigin> found;
                    bool multi = false;
                    std::unordered_set<const void*> visited;
                    if (const Luau::TypeId* ty = checked.astTypes.find(node))
                        collectOriginsFromType(*ty, query.symbolName, moduleName, found, multi, visited);
                    if (const Luau::TypeId* expTy = checked.astExpectedTypes.find(node))
                        collectOriginsFromType(*expTy, query.symbolName, moduleName, found, multi, visited);
                    if (auto smIt = setmetatableExpected.find(node); smIt != setmetatableExpected.end())
                        collectOriginsFromType(smIt->second, query.symbolName, moduleName, found, multi, visited);
                    if (node == activeComponentTable && !activeComponentName.empty())
                    {
                        PropertyOrigin ext;
                        ext.externName = activeComponentName;
                        pushUniqueOrigin(found, ext);
                    }
                    collectFunctionOrigin(checked, item.value, found);
                    if (matchesAnyPropOrigin(found))
                        hasMatchingTarget = true;
                }
            }
        }
        if (hasMatchingTarget)
        {
            if (hasNewNameKey)
            {
                kind = 1;
                line = newNameLine;
                detail = "table literal already defines field '" + newName + "'";
                return false;
            }
            if (const Luau::TypeId* ty = checked.astTypes.find(node))
            {
                std::unordered_set<const void*> checkVisited;
                if (typeHasProperty(*ty, newName, checkVisited))
                {
                    kind = 1;
                    line = node->location.begin.line;
                    detail = "table already defines member '" + newName + "'";
                    return false;
                }
            }
            if (const Luau::TypeId* expTy = checked.astExpectedTypes.find(node))
            {
                std::unordered_set<const void*> checkVisited;
                if (typeHasProperty(*expTy, newName, checkVisited))
                {
                    kind = 1;
                    line = node->location.begin.line;
                    detail = "expected table type already defines member '" + newName + "'";
                    return false;
                }
            }
        }
        return true;
    }

    bool visit(Luau::AstTypeTable* node) override
    {
        if (kind != 0 || query.kind != SYM_PROPERTY)
            return kind == 0;
        bool hasMatchingTarget = false;
        bool hasNewNameProp = false;
        uint32_t newNameLine = node->location.begin.line;
        for (const auto& prop : node->props)
        {
            if (newName == prop.name.value)
            {
                hasNewNameProp = true;
                newNameLine = prop.location.begin.line;
            }
            if (query.symbolName == prop.name.value)
            {
                std::vector<PropertyOrigin> found;
                bool multi = false;
                std::unordered_set<const void*> visited;
                if (const Luau::TypeId* ty = checked.astResolvedTypes.find(node))
                    collectOriginsFromType(*ty, query.symbolName, moduleName, found, multi, visited);
                PropertyOrigin direct;
                direct.module = moduleName;
                direct.tableLoc = node->location;
                direct.propLoc = prop.location;
                pushUniqueOrigin(found, direct);
                if (matchesAnyPropOrigin(found))
                    hasMatchingTarget = true;
            }
        }
        if (hasMatchingTarget)
        {
            if (hasNewNameProp)
            {
                kind = 1;
                line = newNameLine;
                detail = "table type already defines property '" + newName + "'";
                return false;
            }
            if (const Luau::TypeId* ty = checked.astResolvedTypes.find(node))
            {
                std::unordered_set<const void*> checkVisited;
                if (typeHasProperty(*ty, newName, checkVisited))
                {
                    kind = 1;
                    line = node->location.begin.line;
                    detail = "resolved table type already defines property '" + newName + "'";
                    return false;
                }
            }
        }
        return true;
    }
};

std::string formatPropOrigins(const std::vector<PropertyOrigin>& origins)
{
    std::vector<std::string> parts;
    parts.reserve(origins.size() * 3);
    for (const auto& o : origins)
    {
        if (o.hasExtern())
            parts.push_back("E:" + o.externName);
        if (o.hasTable())
        {
            parts.push_back(
                "T:" + o.module + ":" + std::to_string(o.tableLoc.begin.line) + ":" +
                std::to_string(o.tableLoc.begin.column)
            );
        }
        if (o.hasProp())
        {
            parts.push_back(
                "P:" + o.module + ":" + std::to_string(o.propLoc.begin.line) + ":" +
                std::to_string(o.propLoc.begin.column)
            );
        }
        if (o.hasFn())
        {
            parts.push_back(
                "F:" + o.fnModule + ":" + std::to_string(o.fnOrigLoc.begin.line) + ":" +
                std::to_string(o.fnOrigLoc.begin.column)
            );
        }
    }
    std::sort(parts.begin(), parts.end());
    parts.erase(std::unique(parts.begin(), parts.end()), parts.end());
    std::string out;
    for (size_t i = 0; i < parts.size(); ++i)
    {
        if (i > 0)
            out.push_back('|');
        out += parts[i];
    }
    return out;
}

using EngineBindingCallback = void (*)(
    void* user_data,
    uint32_t line,
    uint32_t column,
    uint32_t end_line,
    uint32_t end_column,
    uint32_t kind,
    const char* target,
    size_t target_len
);

// Captures a canonical, pointer-free snapshot of every identifier's semantic binding in a
// module so virtual-snapshot verification can prove a rename altered zero unrelated bindings.
struct BindingSnapshotter : Luau::AstVisitor
{
    Luau::Frontend& frontend;
    const std::string& moduleName;
    const Luau::Module& checked;
    EngineBindingCallback cb;
    void* userData;

    std::vector<std::pair<Luau::Location, std::string>> componentTables;
    std::unordered_map<const Luau::AstLocal*, std::string> componentVars;
    std::unordered_map<const Luau::AstExprTable*, Luau::TypeId> setmetatableExpected;
    std::unordered_map<const Luau::AstLocal*, Luau::Position> implicitSelfFns;
    const Luau::AstStatFunction* activeStatFunc = nullptr;
    const Luau::AstExprTable* activeComponentTable = nullptr;
    std::string activeComponentName;

    BindingSnapshotter(
        Luau::Frontend& frontend,
        const std::string& moduleName,
        const Luau::Module& checked,
        EngineBindingCallback cb,
        void* userData
    )
        : frontend(frontend)
        , moduleName(moduleName)
        , checked(checked)
        , cb(cb)
        , userData(userData)
    {
    }

    bool visit(Luau::AstType*) override
    {
        return true;
    }

    bool visit(Luau::AstTypePack*) override
    {
        return true;
    }

    void emit(const Luau::Location& loc, uint32_t kind, const std::string& target)
    {
        if (!isValidLoc(loc))
            return;
        cb(userData, loc.begin.line, loc.begin.column, loc.end.line, loc.end.column, kind, target.data(), target.size());
    }

    void emitLocalDecl(const Luau::AstLocal* v)
    {
        if (!v || !isValidLoc(v->location))
            return;
        std::string target = "S:none";
        if (v->shadow && isValidLoc(v->shadow->location))
        {
            target = "S:" + moduleName + ":" + std::to_string(v->shadow->location.begin.line) + ":" +
                     std::to_string(v->shadow->location.begin.column);
        }
        emit(v->location, BIND_LOCAL_DECL, target);
    }

    bool visit(Luau::AstStatLocal* node) override
    {
        for (Luau::AstLocal* v : node->vars)
            emitLocalDecl(v);
        return true;
    }

    bool visit(Luau::AstStatLocalFunction* node) override
    {
        emitLocalDecl(node->name);
        return true;
    }

    bool visit(Luau::AstStatFor* node) override
    {
        emitLocalDecl(node->var);
        return true;
    }

    bool visit(Luau::AstStatForIn* node) override
    {
        for (Luau::AstLocal* v : node->vars)
            emitLocalDecl(v);
        return true;
    }

    bool visit(Luau::AstStatClass* node) override
    {
        emitLocalDecl(node->name);
        return true;
    }

    bool visit(Luau::AstExprFunction* node) override
    {
        if (node->self)
            implicitSelfFns.insert_or_assign(node->self, node->location.begin);
        for (Luau::AstLocal* arg : node->args)
            emitLocalDecl(arg);
        return true;
    }

    bool visit(Luau::AstExprLocal* node) override
    {
        std::string target = "L:unknown";
        if (auto it = implicitSelfFns.find(node->local); it != implicitSelfFns.end())
        {
            target = "SELF:" + moduleName + ":" + std::to_string(it->second.line) + ":" + std::to_string(it->second.column);
        }
        else if (node->local && isValidLoc(node->local->location))
        {
            target = "L:" + moduleName + ":" + std::to_string(node->local->location.begin.line) + ":" +
                     std::to_string(node->local->location.begin.column);
        }
        emit(node->location, BIND_LOCAL_USE, target);
        return true;
    }

    bool visit(Luau::AstExprGlobal* node) override
    {
        std::string gname = node->name.value;
        bool isBuiltin = false;
        if (Luau::ScopePtr gs = frontend.globals.globalScope)
            isBuiltin = gs->linearSearchForBinding(gname, true).has_value();
        emit(node->location, BIND_GLOBAL_USE, (isBuiltin ? "GB:" : "GM:") + gname);
        return true;
    }

    bool visit(Luau::AstStatFunction* node) override
    {
        const Luau::AstStatFunction* prev = activeStatFunc;
        activeStatFunc = node;
        if (node->name)
            node->name->visit(this);
        activeStatFunc = prev;
        if (node->func)
            node->func->visit(this);
        return false;
    }

    bool visit(Luau::AstExprCall* node) override
    {
        if (auto comp = matchComponentCall(node))
        {
            std::string prevName = activeComponentName;
            const Luau::AstExprTable* prevTbl = activeComponentTable;
            activeComponentName = comp->name;
            activeComponentTable = comp->propsTable;
            node->func->visit(this);
            for (Luau::AstExpr* arg : node->args)
                arg->visit(this);
            activeComponentName = std::move(prevName);
            activeComponentTable = prevTbl;
            return false;
        }
        return true;
    }

    bool visit(Luau::AstExprIndexName* node) override
    {
        std::string propName = node->index.value;
        std::vector<PropertyOrigin> found;
        bool multi = false;
        std::unordered_set<const void*> visited;
        if (const Luau::TypeId* objTy = checked.astTypes.find(node->expr))
            collectOriginsFromType(*objTy, propName, moduleName, found, multi, visited);
        collectFunctionOrigin(checked, node, found);
        if (activeStatFunc && activeStatFunc->name == node)
            collectFunctionOrigin(checked, activeStatFunc->func, found);
        if (auto* l = node->expr ? node->expr->as<Luau::AstExprLocal>() : nullptr)
        {
            auto it = componentVars.find(l->local);
            if (it != componentVars.end())
            {
                PropertyOrigin co;
                co.module = moduleName;
                co.tableLoc = l->local->location;
                co.propLoc = node->indexLocation;
                co.externName = it->second;
                pushUniqueOrigin(found, co);
            }
        }
        emit(node->indexLocation, BIND_INDEX_NAME, formatPropOrigins(found));
        return true;
    }

    bool visit(Luau::AstExprTable* node) override
    {
        for (const auto& item : node->items)
        {
            if (item.kind == Luau::AstExprTable::Item::Kind::Record && item.key)
            {
                auto* str = item.key->as<Luau::AstExprConstantString>();
                if (!str)
                    continue;
                std::string propName(str->value.data, str->value.size);
                std::vector<PropertyOrigin> found;
                bool multi = false;
                std::unordered_set<const void*> visited;
                if (const Luau::TypeId* ty = checked.astTypes.find(node))
                    collectOriginsFromType(*ty, propName, moduleName, found, multi, visited);
                if (const Luau::TypeId* expTy = checked.astExpectedTypes.find(node))
                    collectOriginsFromType(*expTy, propName, moduleName, found, multi, visited);
                if (auto smIt = setmetatableExpected.find(node); smIt != setmetatableExpected.end())
                    collectOriginsFromType(smIt->second, propName, moduleName, found, multi, visited);
                if (node == activeComponentTable && !activeComponentName.empty())
                {
                    PropertyOrigin ext;
                    ext.externName = activeComponentName;
                    pushUniqueOrigin(found, ext);
                }
                collectFunctionOrigin(checked, item.value, found);
                emit(str->location, BIND_RECORD_KEY, formatPropOrigins(found));
            }
        }
        return true;
    }

    bool visit(Luau::AstStatTypeAlias* node) override
    {
        emit(node->nameLocation, BIND_TYPE_ALIAS_DECL, node->exported ? "TDE" : "TDP");
        return true;
    }

    bool visit(Luau::AstTypeReference* node) override
    {
        if (node->prefix && node->prefixLocation)
        {
            const Luau::AstLocal* local = node->prefixLocal;
            if (!local)
            {
                Luau::ScopePtr scope = Luau::findScopeAtPosition(checked, node->prefixLocation->begin);
                if (auto pair = scope ? scope->linearSearchForBindingPair(node->prefix->value, true) : std::nullopt)
                    local = pair->first.local;
            }
            std::string prefTarget = "PU:" + std::string(node->prefix->value);
            if (local && isValidLoc(local->location))
            {
                prefTarget = "L:" + moduleName + ":" + std::to_string(local->location.begin.line) + ":" +
                             std::to_string(local->location.begin.column);
            }
            emit(*node->prefixLocation, BIND_TYPE_REF_PREFIX, prefTarget);
        }

        std::string tname = node->name.value;
        std::optional<std::string> pref;
        if (node->prefix)
            pref = node->prefix->value;
        Luau::ScopePtr scope = Luau::findScopeAtPosition(checked, node->nameLocation.begin);
        auto resolved = resolveTypeInScope(frontend, moduleName, scope, pref, tname);
        std::string target = "TU:" + tname;
        if (resolved)
        {
            if (resolved->isBuiltin)
                target = "TB:" + tname;
            else
            {
                target = "T:" + resolved->defModule + ":" + std::to_string(resolved->aliasLoc.begin.line) + ":" +
                         std::to_string(resolved->aliasLoc.begin.column);
            }
        }
        emit(node->nameLocation, BIND_TYPE_REF_NAME, target);
        return true;
    }

    bool visit(Luau::AstTypeTable* node) override
    {
        for (const auto& prop : node->props)
        {
            std::string propName = prop.name.value;
            std::vector<PropertyOrigin> found;
            bool multi = false;
            std::unordered_set<const void*> visited;
            if (const Luau::TypeId* ty = checked.astResolvedTypes.find(node))
                collectOriginsFromType(*ty, propName, moduleName, found, multi, visited);
            PropertyOrigin direct;
            direct.module = moduleName;
            direct.tableLoc = node->location;
            direct.propLoc = prop.location;
            pushUniqueOrigin(found, direct);
            emit(prop.location, BIND_TYPE_TABLE_PROP, formatPropOrigins(found));
        }
        return true;
    }
};

} // namespace

extern "C"
{

struct EngineSymbolQueryInfo
{
    uint32_t kind;
    uint32_t flags;
    uint32_t cursor_line;
    uint32_t cursor_column;
    uint32_t cursor_end_line;
    uint32_t cursor_end_column;
    const char* symbol;
    size_t symbol_len;
    const char* def_module;
    size_t def_module_len;
    const char* comp_name;
    size_t comp_name_len;
    size_t origin_module_count;
};

EngineSymbolQuery* engine_analysis_resolve_symbol(
    EngineAnalysis* a,
    const char* name,
    size_t name_len,
    uint32_t line,
    uint32_t column,
    EngineSymbolQueryInfo* info_out
)
{
    if (!a || !a->frontend || !info_out)
        return nullptr;
    std::string module(name, name_len);
    try
    {
        a->frontend->check(module);
        const Luau::SourceModule* source = a->frontend->getSourceModule(module);
        Luau::ModulePtr checked = a->frontend->moduleResolver.getModule(module);
        if (!source || !checked || !source->root)
            return nullptr;

        Luau::Position at{line, column};
        if (Luau::isWithinComment(*source, at))
            return nullptr;

        CursorFinder finder;
        finder.pos = at;
        finder.closed = false;
        source->root->visit(&finder);
        if (finder.best.kind == CursorHit::Kind::None)
        {
            finder.closed = true;
            source->root->visit(&finder);
        }
        if (finder.best.kind == CursorHit::Kind::None)
            return nullptr;

        auto q = std::make_unique<EngineSymbolQuery>();
        q->sourceModule = module;
        q->cursorLoc = finder.best.loc;

        switch (finder.best.kind)
        {
        case CursorHit::Kind::ComponentName:
            q->kind = SYM_COMPONENT;
            q->symbolName = finder.best.componentName;
            q->componentName = finder.best.componentName;
            q->definitionModule = module;
            q->definitionLoc = finder.best.loc;
            q->needsAllModules = true;
            addOriginModule(*q, module);
            break;

        case CursorHit::Kind::TypeRefPrefix:
        {
            const Luau::AstTypeReference* tr = finder.best.typeRef;
            const Luau::AstLocal* local = tr->prefixLocal;
            if (!local && tr->prefix)
            {
                Luau::ScopePtr scope = Luau::findScopeAtPosition(*checked, at);
                if (auto pair = scope ? scope->linearSearchForBindingPair(tr->prefix->value, true) : std::nullopt)
                    local = pair->first.local;
            }
            if (!local)
                return nullptr;
            q->kind = SYM_LOCAL;
            q->symbolName = local->name.value;
            q->definitionModule = module;
            q->definitionLoc = local->location;
            q->targetLocal = local;
            if (finder.implicitSelfLocals.count(local))
                q->implicitSelf = true;
            addOriginModule(*q, module);
            break;
        }

        case CursorHit::Kind::Local:
            q->kind = SYM_LOCAL;
            q->symbolName = finder.best.local->name.value;
            q->definitionModule = module;
            q->definitionLoc = finder.best.local->location;
            q->targetLocal = finder.best.local;
            if (finder.implicitSelfLocals.count(finder.best.local))
                q->implicitSelf = true;
            addOriginModule(*q, module);
            break;

        case CursorHit::Kind::Global:
        {
            std::string gname = finder.best.global->name.value;
            q->symbolName = gname;
            // Check whether declared in `@luau` / `@ofelia` global scope.
            bool inGlobalScope = false;
            bool isEngineComponent = false;
            if (Luau::ScopePtr gs = a->frontend->globals.globalScope)
            {
                if (auto b = gs->linearSearchForBinding(gname, true))
                {
                    inGlobalScope = true;
                    // Check if declared as `ComponentType` (engine or script component).
                    Luau::TypeId ty = Luau::follow(b->typeId);
                    if (const auto* ext = Luau::get<Luau::ExternType>(ty))
                    {
                        if (ext->name == "ComponentType")
                            isEngineComponent = true;
                    }
                    else if (const auto* inter = Luau::get<Luau::IntersectionType>(ty))
                    {
                        for (Luau::TypeId part : inter->parts)
                        {
                            if (const auto* e = Luau::get<Luau::ExternType>(Luau::follow(part)); e && e->name == "ComponentType")
                                isEngineComponent = true;
                        }
                    }
                }
            }
            if (isEngineComponent)
            {
                q->kind = SYM_COMPONENT;
                q->builtinOrigin = true;
                q->needsAllModules = true;
            }
            else if (inGlobalScope)
            {
                q->kind = SYM_BUILTIN;
                q->builtinOrigin = true;
                q->needsAllModules = true;
            }
            else
            {
                // Module-isolated user global: `(module, Global, name)` (ADR 0128 §1).
                q->kind = SYM_GLOBAL;
                q->definitionModule = module;
                q->definitionLoc = finder.best.global->location;
                addOriginModule(*q, module);
            }
            break;
        }

        case CursorHit::Kind::TypeAliasName:
        {
            const Luau::AstStatTypeAlias* ta = finder.best.typeAlias;
            q->kind = SYM_TYPE;
            q->symbolName = ta->name.value;
            q->definitionModule = module;
            q->definitionLoc = ta->nameLocation;
            q->exported = ta->exported;
            addOriginModule(*q, module);
            break;
        }

        case CursorHit::Kind::TypeRefName:
        {
            const Luau::AstTypeReference* tr = finder.best.typeRef;
            std::string tname = tr->name.value;
            std::optional<std::string> pref;
            if (tr->prefix)
                pref = tr->prefix->value;
            Luau::ScopePtr scope = Luau::findScopeAtPosition(*checked, tr->nameLocation.begin);
            auto resolved = resolveTypeInScope(*a->frontend, module, scope, pref, tname);
            q->symbolName = tname;
            if (!resolved || resolved->isBuiltin)
            {
                q->kind = SYM_BUILTIN;
                q->builtinOrigin = true;
                q->needsAllModules = true;
            }
            else
            {
                q->kind = SYM_TYPE;
                q->definitionModule = resolved->defModule;
                q->definitionLoc = resolved->aliasLoc;
                q->exported = resolved->exported;
                addOriginModule(*q, resolved->defModule);
                addOriginModule(*q, module);
            }
            break;
        }

        case CursorHit::Kind::IndexName:
        {
            const Luau::AstExprIndexName* idx = finder.best.indexName;
            q->kind = SYM_PROPERTY;
            q->symbolName = finder.best.propName;
            bool multi = false;
            bool sawBuiltin = false;
            std::unordered_set<const void*> visited;
            if (const Luau::TypeId* objTy = checked->astTypes.find(idx->expr))
                collectOriginsFromType(*objTy, q->symbolName, module, q->propOrigins, multi, visited, 0, &sawBuiltin);
            collectFunctionOrigin(*checked, idx, q->propOrigins);
            if (finder.best.statFunc)
                collectFunctionOrigin(*checked, finder.best.statFunc->func, q->propOrigins);
            {
                ComponentBindingMap compMap;
                source->root->visit(&compMap);
                if (auto* l = idx->expr ? idx->expr->as<Luau::AstExprLocal>() : nullptr)
                {
                    auto it = compMap.vars.find(l->local);
                    if (it != compMap.vars.end())
                    {
                        PropertyOrigin co;
                        co.module = module;
                        co.tableLoc = l->local->location;
                        co.propLoc = idx->indexLocation;
                        co.externName = it->second;
                        pushUniqueOrigin(q->propOrigins, co);
                        q->needsAllModules = true;
                        q->componentName = it->second;
                        if (isComponentReservedField(q->symbolName))
                            q->engineHook = true;
                        else
                            q->isComponentCustomMember = true;
                    }
                }
                for (size_t i = 0; i < q->propOrigins.size(); ++i)
                {
                    for (const auto& ct : compMap.tables)
                    {
                        if (q->propOrigins[i].module == module && q->propOrigins[i].tableLoc == ct.first)
                        {
                            PropertyOrigin ext;
                            ext.externName = ct.second;
                            pushUniqueOrigin(q->propOrigins, ext);
                            q->needsAllModules = true;
                            q->serializedComponentProp = true;
                            q->componentName = ct.second;
                            break;
                        }
                    }
                }
            }
            if (sawBuiltin)
                q->builtinOrigin = true;
            if (q->symbolName == "on_reload" && isPropertyOnModuleReturn(*checked, module, q->symbolName, q->propOrigins))
                q->engineHook = true;
            q->ambiguous = multi || (q->propOrigins.empty() && !q->builtinOrigin);
            for (const auto& o : q->propOrigins)
            {
                if (o.hasExtern())
                {
                    q->needsAllModules = true;
                    if (q->componentName.empty())
                        q->componentName = o.externName;
                }
                addOriginModule(*q, o.module);
                addOriginModule(*q, o.fnModule);
                if (q->definitionModule.empty() && !o.module.empty() && !isBuiltinModule(o.module))
                {
                    q->definitionModule = o.module;
                    q->definitionLoc = o.hasProp() ? o.propLoc : o.tableLoc;
                }
                if (q->definitionModule.empty() && o.hasFn())
                {
                    q->definitionModule = o.fnModule;
                    q->definitionLoc = o.fnOrigLoc;
                }
            }
            addOriginModule(*q, module);
            break;
        }

        case CursorHit::Kind::RecordKey:
        {
            const Luau::AstExprTable* tbl = finder.best.tableExpr;
            q->kind = SYM_PROPERTY;
            q->symbolName = finder.best.propName;
            bool multi = false;
            bool sawBuiltin = false;
            std::unordered_set<const void*> visited;
            if (const Luau::TypeId* expTy = checked->astExpectedTypes.find(tbl))
                collectOriginsFromType(*expTy, q->symbolName, module, q->propOrigins, multi, visited, 0, &sawBuiltin);
            if (const Luau::TypeId* ty = checked->astTypes.find(tbl))
                collectOriginsFromType(*ty, q->symbolName, module, q->propOrigins, multi, visited, 0, &sawBuiltin);
            {
                SetmetatableReturnScanner smScan(*checked);
                source->root->visit(&smScan);
                if (auto smIt = smScan.expected.find(tbl); smIt != smScan.expected.end())
                    collectOriginsFromType(smIt->second, q->symbolName, module, q->propOrigins, multi, visited, 0, &sawBuiltin);
            }
            if (!finder.best.componentName.empty())
            {
                PropertyOrigin ext;
                ext.externName = finder.best.componentName;
                pushUniqueOrigin(q->propOrigins, ext);
                q->needsAllModules = true;
                q->serializedComponentProp = true;
                q->componentName = finder.best.componentName;
            }
            if (!finder.best.systemName.empty() && isSystemLifecycleHook(q->symbolName))
            {
                q->engineHook = true;
                q->componentName = finder.best.systemName;
            }
            // Also include the literal key's own location as a fallback origin.
            PropertyOrigin own;
            own.module = module;
            own.tableLoc = tbl->location;
            own.propLoc = finder.best.loc;
            pushUniqueOrigin(q->propOrigins, own);
            if (sawBuiltin)
                q->builtinOrigin = true;
            if (q->symbolName == "on_reload" && isPropertyOnModuleReturn(*checked, module, q->symbolName, q->propOrigins))
                q->engineHook = true;
            q->ambiguous = multi;
            for (const auto& o : q->propOrigins)
            {
                if (o.hasExtern())
                {
                    q->needsAllModules = true;
                    if (q->componentName.empty())
                        q->componentName = o.externName;
                }
                addOriginModule(*q, o.module);
                addOriginModule(*q, o.fnModule);
                if (q->definitionModule.empty() && !o.module.empty() && !isBuiltinModule(o.module))
                {
                    q->definitionModule = o.module;
                    q->definitionLoc = o.hasProp() ? o.propLoc : o.tableLoc;
                }
            }
            addOriginModule(*q, module);
            break;
        }

        case CursorHit::Kind::TypeTableProp:
        {
            const Luau::AstTypeTable* tt = finder.best.typeTable;
            q->kind = SYM_PROPERTY;
            q->symbolName = finder.best.propName;
            bool multi = false;
            bool sawBuiltin = false;
            std::unordered_set<const void*> visited;
            if (const Luau::TypeId* ty = checked->astResolvedTypes.find(tt))
                collectOriginsFromType(*ty, q->symbolName, module, q->propOrigins, multi, visited, 0, &sawBuiltin);
            PropertyOrigin own;
            own.module = module;
            own.tableLoc = tt->location;
            own.propLoc = finder.best.loc;
            pushUniqueOrigin(q->propOrigins, own);
            q->definitionModule = module;
            q->definitionLoc = finder.best.loc;
            q->exported = finder.best.typeAlias && finder.best.typeAlias->exported;
            q->builtinOrigin = sawBuiltin;
            q->ambiguous = multi;
            addOriginModule(*q, module);
            break;
        }

        case CursorHit::Kind::IndexString:
        {
            const Luau::AstExprIndexExpr* ie = finder.best.indexExpr;
            q->kind = SYM_PROPERTY;
            q->symbolName = finder.best.propName;
            bool multi = false;
            std::unordered_set<const void*> visited;
            if (const Luau::TypeId* objTy = checked->astTypes.find(ie->expr))
                collectOriginsFromType(*objTy, q->symbolName, module, q->propOrigins, multi, visited);
            q->ambiguous = true; // dynamic string access is never unambiguous for rename
            for (const auto& o : q->propOrigins)
            {
                if (o.hasExtern())
                    q->needsAllModules = true;
                addOriginModule(*q, o.module);
                addOriginModule(*q, o.fnModule);
            }
            addOriginModule(*q, module);
            break;
        }

        case CursorHit::Kind::None:
            return nullptr;
        }

        uint32_t flags = 0;
        if (q->exported)
            flags |= FLAG_EXPORTED;
        if (q->ambiguous)
            flags |= FLAG_AMBIGUOUS;
        if (q->needsAllModules)
            flags |= FLAG_NEEDS_ALL_MODULES;
        if (q->serializedComponentProp)
            flags |= FLAG_SERIALIZED_COMPONENT_PROP;
        if (q->engineHook)
            flags |= FLAG_ENGINE_HOOK;
        if (q->builtinOrigin)
            flags |= FLAG_BUILTIN_ORIGIN;
        if (q->implicitSelf)
            flags |= FLAG_IMPLICIT_SELF;
        info_out->kind = q->kind;
        info_out->flags = flags;
        info_out->cursor_line = q->cursorLoc.begin.line;
        info_out->cursor_column = q->cursorLoc.begin.column;
        info_out->cursor_end_line = q->cursorLoc.end.line;
        info_out->cursor_end_column = q->cursorLoc.end.column;
        info_out->symbol = q->symbolName.data();
        info_out->symbol_len = q->symbolName.size();
        info_out->def_module = q->definitionModule.data();
        info_out->def_module_len = q->definitionModule.size();
        info_out->comp_name = q->componentName.data();
        info_out->comp_name_len = q->componentName.size();
        info_out->origin_module_count = q->originModules.size();
        return q.release();
    }
    catch (...)
    {
        return nullptr;
    }
}

void engine_analysis_query_origin_module(
    const EngineSymbolQuery* q,
    size_t index,
    const char** mod_out,
    size_t* mod_len
)
{
    if (!q || index >= q->originModules.size() || !mod_out || !mod_len)
        return;
    *mod_out = q->originModules[index].data();
    *mod_len = q->originModules[index].size();
}

size_t engine_analysis_collect_references(
    EngineAnalysis* a,
    const EngineSymbolQuery* q,
    const char* cand_name,
    size_t cand_len,
    EngineReference* out,
    size_t cap
)
{
    if (!a || !a->frontend || !q)
        return 0;
    std::string module(cand_name, cand_len);
    std::vector<RawRef> found;
    try
    {
        a->frontend->check(module);
        const Luau::SourceModule* source = a->frontend->getSourceModule(module);
        Luau::ModulePtr checked = a->frontend->moduleResolver.getModule(module);
        if (!source || !checked || !source->root)
            return 0;

        ReferenceCollector collector(*a->frontend, *q, module, *checked, found);
        if (q->kind == SYM_PROPERTY)
        {
            bool needComp = q->needsAllModules;
            for (const auto& o : q->propOrigins)
            {
                if (o.hasExtern())
                {
                    needComp = true;
                    break;
                }
            }
            if (needComp)
            {
                ComponentBindingMap compMap;
                source->root->visit(&compMap);
                collector.componentTables = std::move(compMap.tables);
                collector.componentVars = std::move(compMap.vars);
            }
        }
        source->root->visit(&collector);
    }
    catch (...)
    {
        found.clear();
    }

    size_t n = found.size() < cap ? found.size() : cap;
    for (size_t i = 0; i < n; ++i)
    {
        const Luau::Location& l = found[i].loc;
        out[i] = EngineReference{
            l.begin.line,
            l.begin.column,
            l.end.line,
            l.end.column,
            found[i].kind,
        };
    }
    return found.size();
}

void engine_analysis_free_symbol_query(EngineSymbolQuery* q)
{
    delete q;
}

int engine_analysis_has_parse_error(
    EngineAnalysis* a,
    const char* mod_name,
    size_t mod_len,
    uint32_t* line_out,
    const char** msg_out,
    size_t* msg_len
)
{
    if (!a || !a->frontend || !line_out || !msg_out || !msg_len)
        return 0;
    a->messages.clear();
    std::string module(mod_name, mod_len);
    try
    {
        a->frontend->check(module);
        const Luau::SourceModule* source = a->frontend->getSourceModule(module);
        if (!source || source->parseErrors.empty())
            return 0;
        const Luau::ParseError& first = source->parseErrors[0];
        *line_out = first.getLocation().begin.line;
        a->messages.push_back(first.getMessage());
        *msg_out = a->messages[0].data();
        *msg_len = a->messages[0].size();
        return 1;
    }
    catch (const std::exception& e)
    {
        *line_out = 0;
        a->messages.push_back(e.what());
        *msg_out = a->messages[0].data();
        *msg_len = a->messages[0].size();
        return 1;
    }
    catch (...)
    {
        *line_out = 0;
        a->messages.push_back("parse error");
        *msg_out = a->messages[0].data();
        *msg_len = a->messages[0].size();
        return 1;
    }
}

int engine_analysis_module_declares_component(
    EngineAnalysis* a,
    const char* mod_name,
    size_t mod_len,
    const char* comp_name,
    size_t comp_len,
    const char* prop_name,
    size_t prop_len
)
{
    if (!a || !a->frontend)
        return 0;
    std::string module(mod_name, mod_len);
    try
    {
        a->frontend->check(module);
        const Luau::SourceModule* source = a->frontend->getSourceModule(module);
        if (!source || !source->root)
            return 0;
        ComponentDeclFinder finder;
        finder.targetComp.assign(comp_name, comp_len);
        if (prop_name && prop_len > 0)
            finder.targetProp.assign(prop_name, prop_len);
        source->root->visit(&finder);
        return finder.result;
    }
    catch (...)
    {
        return 0;
    }
}

int engine_analysis_check_collision(
    EngineAnalysis* a,
    const EngineSymbolQuery* q,
    const char* cand_name,
    size_t cand_len,
    const char* new_name,
    size_t new_len,
    uint32_t* line_out,
    const char** detail_out,
    size_t* detail_len
)
{
    if (!a || !a->frontend || !q || !line_out || !detail_out || !detail_len)
        return 0;
    a->messages.clear();
    std::string module(cand_name, cand_len);
    std::string targetName(new_name, new_len);
    try
    {
        a->frontend->check(module);
        const Luau::SourceModule* source = a->frontend->getSourceModule(module);
        Luau::ModulePtr checked = a->frontend->moduleResolver.getModule(module);
        if (!source || !checked || !source->root)
            return 0;

        auto fail = [&](int code, uint32_t line, std::string msg) -> int
        {
            *line_out = line;
            a->messages.push_back(std::move(msg));
            *detail_out = a->messages[0].data();
            *detail_len = a->messages[0].size();
            return code;
        };

        if (q->kind == SYM_PROPERTY)
        {
            if (q->isComponentCustomMember && isComponentReservedField(targetName))
            {
                return fail(
                    2,
                    q->cursorLoc.begin.line,
                    "'" + targetName + "' is a reserved engine lifecycle hook or component field"
                );
            }
            if (targetName == "on_reload" && isPropertyOnModuleReturn(*checked, module, q->symbolName, q->propOrigins))
            {
                return fail(2, q->cursorLoc.begin.line, "'on_reload' is a reserved engine hot-reload hook");
            }
        }
        else if (q->kind == SYM_TYPE)
        {
            if (isBuiltinPrimitiveTypeName(targetName))
                return fail(2, q->definitionLoc.begin.line, "shadows built-in Luau type '" + targetName + "'");
            if (Luau::ScopePtr gs = a->frontend->globals.globalScope)
            {
                if (gs->builtinTypeNames.contains(targetName) || gs->exportedTypeBindings.count(targetName) ||
                    gs->privateTypeBindings.count(targetName))
                {
                    return fail(2, q->definitionLoc.begin.line, "shadows built-in or engine type '" + targetName + "'");
                }
            }
            if (module == q->definitionModule)
            {
                Luau::ScopePtr scope = Luau::findScopeAtPosition(*checked, q->definitionLoc.begin);
                Luau::ScopePtr globalScope = a->frontend->globals.globalScope;
                // `AstStatTypeAlias` creates its own child scope for generic parameters; walk up
                // to the actual scope that declares `q->symbolName`.
                Luau::ScopePtr declScope = scope;
                while (declScope && declScope != globalScope &&
                       !declScope->exportedTypeBindings.count(q->symbolName) &&
                       !declScope->privateTypeBindings.count(q->symbolName))
                {
                    declScope = declScope->parent;
                }
                if (declScope && declScope != globalScope)
                {
                    if (declScope->exportedTypeBindings.count(targetName) ||
                        declScope->privateTypeBindings.count(targetName))
                    {
                        uint32_t existingLine = q->definitionLoc.begin.line;
                        if (auto locIt = declScope->typeAliasNameLocations.find(targetName);
                            locIt != declScope->typeAliasNameLocations.end())
                            existingLine = locIt->second.begin.line;
                        return fail(1, existingLine, "type '" + targetName + "' is already declared in this scope");
                    }
                    for (Luau::ScopePtr s = declScope->parent; s && s != globalScope; s = s->parent)
                    {
                        if (s->exportedTypeBindings.count(targetName) || s->privateTypeBindings.count(targetName))
                        {
                            uint32_t existingLine = q->definitionLoc.begin.line;
                            if (auto locIt = s->typeAliasNameLocations.find(targetName);
                                locIt != s->typeAliasNameLocations.end())
                                existingLine = locIt->second.begin.line;
                            return fail(2, existingLine, "would shadow outer type '" + targetName + "'");
                        }
                    }
                }
            }
            return 0;
        }
        else if (q->kind == SYM_GLOBAL && module == q->sourceModule)
        {
            if (Luau::ScopePtr gs = a->frontend->globals.globalScope)
            {
                if (gs->linearSearchForBinding(targetName, true))
                {
                    return fail(
                        2,
                        q->definitionLoc.begin.line,
                        "collides with built-in or engine global '" + targetName + "'"
                    );
                }
            }
        }

        CollisionScanner scanner(*q, module, *checked, targetName);
        if (q->kind == SYM_PROPERTY)
        {
            ComponentBindingMap compMap;
            source->root->visit(&compMap);
            scanner.componentTables = std::move(compMap.tables);
            scanner.componentVars = std::move(compMap.vars);
            SetmetatableReturnScanner smScan(*checked);
            source->root->visit(&smScan);
            scanner.setmetatableExpected = std::move(smScan.expected);
        }
        source->root->visit(&scanner);
        if (scanner.kind != 0)
            return fail(scanner.kind, scanner.line, std::move(scanner.detail));
        return 0;
    }
    catch (...)
    {
        return 0;
    }
}

void engine_analysis_snapshot_bindings(
    EngineAnalysis* a,
    const char* mod_name,
    size_t mod_len,
    EngineBindingCallback cb,
    void* user_data
)
{
    if (!a || !a->frontend || !cb)
        return;
    std::string module(mod_name, mod_len);
    try
    {
        a->frontend->check(module);
        const Luau::SourceModule* source = a->frontend->getSourceModule(module);
        Luau::ModulePtr checked = a->frontend->moduleResolver.getModule(module);
        if (!source || !checked || !source->root)
            return;

        BindingSnapshotter snap(*a->frontend, module, *checked, cb, user_data);
        ComponentBindingMap compMap;
        source->root->visit(&compMap);
        snap.componentTables = std::move(compMap.tables);
        snap.componentVars = std::move(compMap.vars);
        SetmetatableReturnScanner smScan(*checked);
        source->root->visit(&smScan);
        snap.setmetatableExpected = std::move(smScan.expected);
        source->root->visit(&snap);
    }
    catch (...)
    {
    }
}

} // extern "C"
