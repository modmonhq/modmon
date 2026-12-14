FROM mcr.microsoft.com/dotnet/sdk:11.0-alpine@sha256:92a0af16d2c12d44bcbac29e985153764654e7242a42f3627cb5e03aa0a71a73 AS restore
WORKDIR /source
COPY Example.Api.csproj packages.lock.json ./
RUN dotnet restore --locked-mode

FROM restore AS development
COPY . .
CMD ["dotnet", "watch", "run", "--no-launch-profile", "--urls", "http://+:8080"]

FROM development AS build
RUN dotnet publish \
    --configuration Release \
    --no-restore \
    --output /app \
    /p:UseAppHost=false

FROM mcr.microsoft.com/dotnet/aspnet:11.0-alpine@sha256:2ed709f1f77e0d3fd033bbf28d8b183ad636e0fe7aae11eb6a58c78b5d5ea11c
WORKDIR /app
COPY --from=build /app .
USER $APP_UID
EXPOSE 8080
ENTRYPOINT ["dotnet", "Example.Api.dll"]
