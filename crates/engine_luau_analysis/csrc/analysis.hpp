#pragma once

// Internal C++ header shared between `analysis.cpp` and `references.cpp` in
// `engine_luau_analysis` (ADR 0107 §6, ADR 0128).

#include "Luau/Ast.h"
#include "Luau/AstQuery.h"
#include "Luau/FileResolver.h"
#include "Luau/Frontend.h"

#include <cstddef>
#include <cstdint>
#include <fstream>
#include <memory>
#include <optional>
#include <sstream>
#include <string>
#include <unordered_map>
#include <vector>

// Rust resolver callback provided by `engine_luau_analysis` (backed by
// `engine_script::require::resolve_module_path`, ADR 0128): resolves `spec` from
// `from_module` into `out_buf` (capacity `out_cap`). Returns resolved byte length, or 0
// when unresolved.
using EngineResolveFn = size_t (*)(
    void* user_data,
    const char* from_module,
    size_t from_len,
    const char* spec,
    size_t spec_len,
    char* out_buf,
    size_t out_cap
);

// A module's name is its project-relative path with `/`.
struct ProjectFiles : Luau::FileResolver
{
    std::string root;
    std::unordered_map<std::string, std::string> open;
    void* resolve_ctx = nullptr;
    EngineResolveFn resolve_cb = nullptr;

    static void stripUtf8Bom(std::string& s)
    {
        if (s.size() >= 3 && static_cast<unsigned char>(s[0]) == 0xEF &&
            static_cast<unsigned char>(s[1]) == 0xBB && static_cast<unsigned char>(s[2]) == 0xBF)
            s.erase(0, 3);
    }

    std::optional<std::string> text(const std::string& name) const
    {
        if (auto it = open.find(name); it != open.end())
        {
            std::string copy = it->second;
            stripUtf8Bom(copy);
            return copy;
        }
        std::ifstream file(root + "/" + name, std::ios::binary);
        if (!file)
            return std::nullopt;
        std::ostringstream out;
        out << file.rdbuf();
        std::string s = out.str();
        stripUtf8Bom(s);
        return s;
    }

    std::optional<Luau::SourceCode> readSource(const Luau::ModuleName& name) override
    {
        auto source = text(name);
        if (!source)
            return std::nullopt;
        return Luau::SourceCode{*source, Luau::SourceCode::Module};
    }

    std::optional<Luau::ModuleInfo> resolveModule(
        const Luau::ModuleInfo* context,
        Luau::AstExpr* expr,
        const Luau::TypeCheckLimits&
    ) override
    {
        auto* string = expr ? expr->as<Luau::AstExprConstantString>() : nullptr;
        if (!string || !context)
            return std::nullopt;
        std::string path(string->value.data, string->value.size);
        if (resolve_cb)
        {
            char buf[2048];
            size_t n = resolve_cb(
                resolve_ctx,
                context->name.data(),
                context->name.size(),
                path.data(),
                path.size(),
                buf,
                sizeof(buf)
            );
            if (n > 0 && n <= sizeof(buf))
                return Luau::ModuleInfo{std::string(buf, n)};
            if (n > sizeof(buf))
            {
                std::string dyn(n, '\0');
                size_t n2 = resolve_cb(
                    resolve_ctx,
                    context->name.data(),
                    context->name.size(),
                    path.data(),
                    path.size(),
                    dyn.data(),
                    dyn.size()
                );
                if (n2 > 0 && n2 <= dyn.size())
                {
                    dyn.resize(n2);
                    return Luau::ModuleInfo{std::move(dyn)};
                }
            }
            return std::nullopt;
        }
        // Fallback when no Rust resolver callback is attached.
        if (path.rfind("./", 0) != 0 && path.rfind("../", 0) != 0)
            return std::nullopt;
        std::string from = context->name;
        size_t slash = from.find_last_of('/');
        std::string joined = slash == std::string::npos ? path : from.substr(0, slash + 1) + path;
        std::string name = normalize(joined);
        if (name.empty())
            return std::nullopt;
        for (const std::string& candidate : {name + ".luau", name + "/init.luau"})
        {
            if (open.count(candidate) || std::ifstream(root + "/" + candidate, std::ios::binary))
                return Luau::ModuleInfo{candidate};
        }
        return std::nullopt;
    }

    std::string getHumanReadableModuleName(const Luau::ModuleName& name) const override
    {
        return name;
    }

    static std::string normalize(const std::string& path)
    {
        std::vector<std::string> parts;
        size_t start = 0;
        while (start <= path.size())
        {
            size_t end = path.find('/', start);
            if (end == std::string::npos)
                end = path.size();
            std::string part = path.substr(start, end - start);
            if (part == "..")
            {
                if (parts.empty())
                    return {};
                parts.pop_back();
            }
            else if (!part.empty() && part != ".")
                parts.push_back(part);
            start = end + 1;
        }
        std::string out;
        for (const std::string& part : parts)
        {
            if (!out.empty())
                out += '/';
            out += part;
        }
        return out;
    }
};

struct EngineAnalysis
{
    ProjectFiles files;
    Luau::NullConfigResolver configs;
    std::unique_ptr<Luau::Frontend> frontend;
    bool new_solver = true;
    std::vector<std::string> messages;
};
