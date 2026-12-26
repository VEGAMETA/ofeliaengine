// Semantic symbol resolution and cross-file reference collection for Luau 0.736
// (ADR 0128). Runs strictly within one active `Luau::Frontend` snapshot: `AstLocal*`
// pointers are never stored across Frontend mutations and never cross FFI.

#include "analysis.hpp"

#include "Luau/Ast.h"
#include "Luau/AstQuery.h"
#include "Luau/Module.h"
#include "Luau/Scope.h"
#include "Luau/Type.h"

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
// and `ExternType`. Sets `sawMultipleUnrelated` when a union mixes distinct owners.
void collectOriginsFromType(
    Luau::TypeId ty,
    const std::string& propName,
    const std::string& fallbackModule,
    std::vector<PropertyOrigin>& out,
    bool& sawMultipleUnrelated,
    std::unordered_set<const void*>& visited,
    int depth = 0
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
        collectOriginsFromType(mt->table, propName, fallbackModule, out, sawMultipleUnrelated, visited, depth + 1);
        Luau::TypeId meta = Luau::follow(mt->metatable);
        if (const auto* metaTbl = Luau::get<Luau::TableType>(meta))
        {
            auto idx = metaTbl->props.find("__index");
            if (idx != metaTbl->props.end() && idx->second.readTy)
            {
                collectOriginsFromType(*idx->second.readTy, propName, fallbackModule, out, sawMultipleUnrelated, visited, depth + 1);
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
            collectOriginsFromType(part, propName, fallbackModule, out, sawMultipleUnrelated, visited, depth + 1);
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
            collectOriginsFromType(f, propName, fallbackModule, branch, sawMultipleUnrelated, visited, depth + 1);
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
    bool exported = false;
    bool ambiguous = false;
    bool needsAllModules = false;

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

    bool visit(Luau::AstExprFunction* node) override
    {
        if (query.kind == SYM_LOCAL && moduleName == query.sourceModule)
        {
            for (Luau::AstLocal* arg : node->args)
            {
                if (arg == query.targetLocal)
                    addUniqueRef(out, arg->location, REF_DEFINITION);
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

} // namespace

extern "C"
{

struct EngineSymbolQueryInfo
{
    uint32_t kind;
    uint32_t flags; // 1 = exported, 2 = ambiguous, 4 = needs_all_modules
    const char* symbol;
    size_t symbol_len;
    const char* def_module;
    size_t def_module_len;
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

        switch (finder.best.kind)
        {
        case CursorHit::Kind::ComponentName:
            q->kind = SYM_COMPONENT;
            q->symbolName = finder.best.componentName;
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
            addOriginModule(*q, module);
            break;
        }

        case CursorHit::Kind::Local:
            q->kind = SYM_LOCAL;
            q->symbolName = finder.best.local->name.value;
            q->definitionModule = module;
            q->definitionLoc = finder.best.local->location;
            q->targetLocal = finder.best.local;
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
                q->needsAllModules = true;
            }
            else if (inGlobalScope)
            {
                q->kind = SYM_BUILTIN;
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
            std::unordered_set<const void*> visited;
            if (const Luau::TypeId* objTy = checked->astTypes.find(idx->expr))
                collectOriginsFromType(*objTy, q->symbolName, module, q->propOrigins, multi, visited);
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
                            break;
                        }
                    }
                }
            }
            q->ambiguous = multi || q->propOrigins.empty();
            for (const auto& o : q->propOrigins)
            {
                if (o.hasExtern())
                    q->needsAllModules = true;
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
            std::unordered_set<const void*> visited;
            if (const Luau::TypeId* expTy = checked->astExpectedTypes.find(tbl))
                collectOriginsFromType(*expTy, q->symbolName, module, q->propOrigins, multi, visited);
            if (const Luau::TypeId* ty = checked->astTypes.find(tbl))
                collectOriginsFromType(*ty, q->symbolName, module, q->propOrigins, multi, visited);
            if (!finder.best.componentName.empty())
            {
                PropertyOrigin ext;
                ext.externName = finder.best.componentName;
                pushUniqueOrigin(q->propOrigins, ext);
                q->needsAllModules = true;
            }
            // Also include the literal key's own location as a fallback origin.
            PropertyOrigin own;
            own.module = module;
            own.tableLoc = tbl->location;
            own.propLoc = finder.best.loc;
            pushUniqueOrigin(q->propOrigins, own);
            q->ambiguous = multi;
            for (const auto& o : q->propOrigins)
            {
                if (o.hasExtern())
                    q->needsAllModules = true;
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
            std::unordered_set<const void*> visited;
            if (const Luau::TypeId* ty = checked->astResolvedTypes.find(tt))
                collectOriginsFromType(*ty, q->symbolName, module, q->propOrigins, multi, visited);
            PropertyOrigin own;
            own.module = module;
            own.tableLoc = tt->location;
            own.propLoc = finder.best.loc;
            pushUniqueOrigin(q->propOrigins, own);
            q->definitionModule = module;
            q->definitionLoc = finder.best.loc;
            q->exported = finder.best.typeAlias && finder.best.typeAlias->exported;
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
            flags |= 1;
        if (q->ambiguous)
            flags |= 2;
        if (q->needsAllModules)
            flags |= 4;
        info_out->kind = q->kind;
        info_out->flags = flags;
        info_out->symbol = q->symbolName.data();
        info_out->symbol_len = q->symbolName.size();
        info_out->def_module = q->definitionModule.data();
        info_out->def_module_len = q->definitionModule.size();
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

} // extern "C"
